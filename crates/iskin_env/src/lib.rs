//! iskin_env — environment representative (observation only).
//!
//! Reads files, lists directories, checks existence and metadata — all within a
//! sandboxed workspace root. Every path is validated before any filesystem
//! access: paths that escape the root are rejected with an error.
//!
//! This crate is **read-only**. Mutations live in `iskin_tools`, not here (W4).

use std::path::PathBuf;

use iskin_types::traits::Environment;
use iskin_types::{FileEntry, FileMetadata, IskinError};

/// Observer of the filesystem within a workspace root.
///
/// All path operations are sandboxed: relative paths are resolved against the
/// workspace root and validated to prevent directory-traversal escapes.
pub struct Env {
    /// The raw workspace root as provided at construction.
    workspace_root: PathBuf,
    /// Canonical form of the workspace root. Used as the prefix guard for
    /// all resolved paths.
    resolved_root: PathBuf,
}

impl Env {
    /// Create a new environment observer with the given workspace root.
    ///
    /// The root is canonicalized eagerly. If canonicalization fails (e.g. the
    /// path does not exist yet), the raw path is kept as-is and individual
    /// operations will produce clear IO errors.
    pub fn new(workspace_root: PathBuf) -> Self {
        let resolved_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.clone());
        Env {
            workspace_root,
            resolved_root,
        }
    }

    // ── path resolution ──────────────────────────────────────────────────

    /// Resolve a relative path against the workspace root and validate that it
    /// stays within the root.
    ///
    /// Existing paths are canonicalized directly (resolves symlinks and
    /// `..`). Non-existent paths — e.g. files about to be created — are
    /// resolved by canonicalizing their deepest **existing** ancestor and
    /// re-appending the non-existent remainder. `canonicalize()` fails on
    /// paths that do not exist, so calling it on the full candidate would
    /// wrongly reject every new file as an escape.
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
                        return Err(IskinError::Env(format!(
                            "path escape rejected: '{}' has no existing ancestor",
                            relative_path,
                        )))
                    }
                };
            }

            let canonical_existing = existing.canonicalize().map_err(|error| {
                IskinError::Env(format!("cannot resolve '{}': {}", relative_path, error))
            })?;

            let remainder = candidate.strip_prefix(&existing).map_err(|_| {
                IskinError::Env(format!(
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
                return Err(IskinError::Env(format!(
                    "path escape rejected: '{}' contains parent-dir components \
                     in a non-existent path",
                    relative_path,
                )));
            }

            canonical_existing.join(remainder)
        };

        if !canonical_candidate.starts_with(&self.resolved_root) {
            return Err(IskinError::Env(format!(
                "path escape rejected: '{}' resolves outside workspace root",
                relative_path,
            )));
        }

        Ok(canonical_candidate)
    }
}

impl Environment for Env {
    fn observe(&self) -> Result<Vec<iskin_types::Fact>, IskinError> {
        // TODO: produce structured facts about the workspace — file tree,
        // installed programs, system info. For M1 the snapshot is empty;
        // callers use the granular methods (read_file, list_directory, etc.)
        // directly.
        Ok(Vec::new())
    }

    fn read_file(&self, path: &str, max_bytes: usize) -> Result<String, IskinError> {
        let resolved = self.resolve_safe(path)?;
        let content = std::fs::read_to_string(&resolved)
            .map_err(|error| IskinError::Env(format!("cannot read '{}': {}", path, error)))?;

        // Truncate at a UTF-8 character boundary so we never split a
        // multi-byte code point.
        if content.len() <= max_bytes {
            return Ok(content);
        }

        let mut result = String::with_capacity(max_bytes);
        for character in content.chars() {
            if result.len() + character.len_utf8() > max_bytes {
                break;
            }
            result.push(character);
        }
        Ok(result)
    }

    fn list_directory(&self, path: &str) -> Result<Vec<FileEntry>, IskinError> {
        let resolved = self.resolve_safe(path)?;
        let directory_entries = std::fs::read_dir(&resolved).map_err(|error| {
            IskinError::Env(format!("cannot list directory '{}': {}", path, error))
        })?;

        let mut entries = Vec::new();
        for directory_entry in directory_entries {
            let directory_entry = directory_entry.map_err(|error| {
                IskinError::Env(format!(
                    "cannot read directory entry in '{}': {}",
                    path, error,
                ))
            })?;

            let file_type = directory_entry.file_type().map_err(|error| {
                IskinError::Env(format!(
                    "cannot determine file type for entry in '{}': {}",
                    path, error,
                ))
            })?;

            let metadata = directory_entry.metadata().map_err(|error| {
                IskinError::Env(format!(
                    "cannot read metadata for entry in '{}': {}",
                    path, error,
                ))
            })?;

            let entry_path = directory_entry.path();
            let relative_path = entry_path.strip_prefix(&self.resolved_root).map_err(|_| {
                IskinError::Env(format!(
                    "directory entry '{}' lies outside workspace root",
                    entry_path.display(),
                ))
            })?;

            entries.push(FileEntry {
                name: directory_entry.file_name().to_string_lossy().to_string(),
                path: relative_path.to_string_lossy().to_string(),
                is_directory: file_type.is_dir(),
                size_bytes: metadata.len(),
            });
        }

        Ok(entries)
    }

    fn file_exists(&self, path: &str) -> bool {
        // If the path escapes or cannot be resolved, treat it as non-existent
        // rather than panicking. This is a deliberate conservative choice:
        // from the observer's perspective, inaccessible ≡ absent.
        self.resolve_safe(path)
            .map(|resolved| resolved.exists())
            .unwrap_or(false)
    }

    fn file_metadata(&self, path: &str) -> Result<FileMetadata, IskinError> {
        let resolved = self.resolve_safe(path)?;
        let metadata = std::fs::metadata(&resolved).map_err(|error| {
            IskinError::Env(format!("cannot read metadata for '{}': {}", path, error,))
        })?;

        let modified_at = metadata
            .modified()
            .map_err(|error| {
                IskinError::Env(format!(
                    "cannot read modification time for '{}': {}",
                    path, error,
                ))
            })?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| {
                IskinError::Env(format!(
                    "modification time for '{}' is before Unix epoch: {}",
                    path, error,
                ))
            })?
            .as_secs();

        Ok(FileMetadata {
            size_bytes: metadata.len(),
            modified_at,
            is_directory: metadata.is_dir(),
            // On Unix, the readable check uses the actual permission bits of
            // the file, not the process's effective uid/gid. This is a
            // reasonable approximation for the observer.
            is_readable: !metadata.permissions().readonly(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;

    /// Helper: create an Env with a temp directory and write a file inside it.
    fn setup_env_with_file(filename: &str, content: &str) -> (tempfile::TempDir, Env, PathBuf) {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let file_path = temp_dir.path().join(filename);
        let mut file = fs::File::create(&file_path).expect("failed to create test file");
        file.write_all(content.as_bytes())
            .expect("failed to write test file");
        let env = Env::new(temp_dir.path().to_path_buf());
        (temp_dir, env, file_path)
    }

    // ── read_file ───────────────────────────────────────────────────────

    #[test]
    fn read_file_within_workspace() {
        let (_temp_dir, env, _file_path) = setup_env_with_file("hello.txt", "Hello, IskIn!");
        let result = env.read_file("hello.txt", 1024).expect("read_file failed");
        assert_eq!(result, "Hello, IskIn!");
    }

    #[test]
    fn read_file_empty() {
        let (_temp_dir, env, _file_path) = setup_env_with_file("empty.txt", "");
        let result = env.read_file("empty.txt", 1024).expect("read_file failed");
        assert_eq!(result, "");
    }

    #[test]
    fn read_file_nonexistent() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let result = env.read_file("ghost.file", 1024);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("cannot read"));
        assert!(error_message.contains("ghost.file"));
    }

    #[test]
    fn read_file_exceeds_max_bytes() {
        let content = "0123456789".repeat(10); // 100 bytes
        let (_temp_dir, env, _file_path) = setup_env_with_file("numbers.txt", &content);
        let result = env.read_file("numbers.txt", 25).expect("read_file failed");
        // Should be ≤ 25 bytes and a prefix of the original content.
        assert!(result.len() <= 25);
        assert!(content.starts_with(&result));
    }

    #[test]
    fn read_file_max_bytes_exact() {
        let content = "0123456789"; // 10 bytes
        let (_temp_dir, env, _file_path) = setup_env_with_file("exact.txt", content);
        let result = env.read_file("exact.txt", 10).expect("read_file failed");
        assert_eq!(result.len(), 10);
        assert_eq!(result, content);
    }

    #[test]
    fn read_file_max_bytes_utf8_boundary() {
        let content = "привет мир"; // Cyrillic, each char is 2 bytes
        let (_temp_dir, env, _file_path) = setup_env_with_file("cyrillic.txt", content);
        // 5 bytes would split the third character (3 chars * 2 = 6 bytes, so 5
        // falls mid-character). Must get exactly 2 chars (4 bytes), not a split
        // byte sequence.
        let result = env.read_file("cyrillic.txt", 5).expect("read_file failed");
        assert_eq!(result, "пр"); // 2 chars × 2 bytes = 4 bytes ≤ 5
                                  // Verify it is valid UTF-8 by checking we can iterate chars.
        let char_count: Vec<char> = result.chars().collect();
        assert_eq!(char_count.len(), 2);
    }

    #[test]
    fn read_file_path_escape_with_dot_dot_slash() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // "../../../etc/passwd" escapes any temp dir (goes to /etc/passwd).
        let result = env.read_file("../../../etc/passwd", 1024);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape") || error_message.contains("outside"),
            "expected 'escape' or 'outside' in error, got: {}",
            error_message,
        );
    }

    #[test]
    fn read_file_path_escape_simple_parent() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // A single ".." goes to the parent of the temp dir — outside the root.
        let result = env.read_file("..", 1024);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape") || error_message.contains("outside"),
            "expected 'escape' or 'outside' in error, got: {}",
            error_message,
        );
    }

    #[test]
    fn read_file_path_escape_double_parent() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let result = env.read_file("../..", 1024);
        assert!(result.is_err());
    }

    // ── list_directory ──────────────────────────────────────────────────

    #[test]
    fn list_directory_empty() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let entries = env.list_directory(".").expect("list_directory failed");
        assert!(entries.is_empty());
    }

    #[test]
    fn list_directory_with_files() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        fs::write(temp_dir.path().join("alpha.txt"), "alpha").expect("write");
        fs::write(temp_dir.path().join("beta.txt"), "beta content").expect("write");
        fs::create_dir(temp_dir.path().join("subdir")).expect("mkdir");

        let env = Env::new(temp_dir.path().to_path_buf());
        let entries = env.list_directory(".").expect("list_directory failed");

        // Sort for deterministic comparison.
        let mut names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["alpha.txt", "beta.txt", "subdir"]);

        // Check individual entries.
        let alpha = entries
            .iter()
            .find(|entry| entry.name == "alpha.txt")
            .expect("alpha not found");
        assert!(!alpha.is_directory);
        assert_eq!(alpha.size_bytes, 5);

        let subdir = entries
            .iter()
            .find(|entry| entry.name == "subdir")
            .expect("subdir not found");
        assert!(subdir.is_directory);
    }

    #[test]
    fn list_directory_nonexistent() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let result = env.list_directory("no_such_dir");
        assert!(result.is_err());
    }

    // ── resolve_safe (non-existent paths) ───────────────────────────────

    #[test]
    fn resolve_safe_nonexistent_file() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // File does not exist — must still resolve inside the workspace.
        let resolved = env
            .resolve_safe("newfile.txt")
            .expect("resolve_safe should succeed for a non-existent file");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert!(resolved.starts_with(&canonical_root));
        assert_eq!(resolved.file_name().unwrap(), "newfile.txt");
    }

    #[test]
    fn resolve_safe_nonexistent_nested_path() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // Neither the file nor its parent directories exist.
        let resolved = env
            .resolve_safe("a/b/c/newfile.txt")
            .expect("resolve_safe should succeed for a non-existent nested path");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert_eq!(resolved, canonical_root.join("a/b/c/newfile.txt"));
    }

    #[test]
    fn resolve_safe_nonexistent_escape_rejected() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // Non-existent path that escapes the root must still be rejected.
        let result = env.resolve_safe("../no_such_file_iskin_env_test.txt");
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape") || error_message.contains("outside"),
            "expected path escape error, got: {}",
            error_message,
        );
    }

    #[test]
    fn resolve_safe_new_file_in_existing_subdir() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        fs::create_dir(temp_dir.path().join("subdir")).expect("mkdir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // The parent directory exists but the file does not — this is the
        // exact WriteFile("Cargo.toml") demo-bug shape one level down.
        let resolved = env
            .resolve_safe("subdir/newfile.txt")
            .expect("resolve_safe should succeed for a new file in an existing subdir");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert_eq!(resolved, canonical_root.join("subdir/newfile.txt"));
    }

    #[test]
    fn resolve_safe_escape_through_nonexistent_dir_rejected() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // `ghost/` does not exist, so canonicalize() cannot resolve the `..`
        // components — the parent-dir check on the remainder must catch it.
        let result = env.resolve_safe("ghost/../../escape.txt");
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
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // Path::join replaces the base entirely when given an absolute path,
        // so "/etc/passwd" bypasses the root join — the prefix guard must
        // reject it.
        let result = env.resolve_safe("/etc/passwd");
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("escape") || error_message.contains("outside"),
            "expected path escape error, got: {}",
            error_message,
        );
    }

    #[test]
    fn resolve_safe_absolute_nonexistent_path_rejected() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // Absolute AND non-existent: exercises the walk-up branch with an
        // ancestor ("/") that lies outside the workspace root.
        let result = env.resolve_safe("/no_such_dir_iskin_env_test/file.txt");
        assert!(result.is_err());
    }

    #[test]
    fn resolve_safe_empty_path_resolves_to_root() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // join("") keeps the root itself — must resolve to the workspace
        // root, never escape and never error.
        let resolved = env
            .resolve_safe("")
            .expect("resolve_safe should succeed for the empty path");
        let canonical_root = temp_dir.path().canonicalize().expect("canonicalize root");
        assert_eq!(resolved, canonical_root);
    }

    // ── file_exists ─────────────────────────────────────────────────────

    #[test]
    fn file_exists_true() {
        let (_temp_dir, env, _file_path) = setup_env_with_file("present.txt", "content");
        assert!(env.file_exists("present.txt"));
    }

    #[test]
    fn file_exists_false() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        assert!(!env.file_exists("missing.txt"));
    }

    #[test]
    fn file_exists_with_escape_path_returns_false() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        // Path escapes outside root — must return false, not panic.
        assert!(!env.file_exists("../../../etc/passwd"));
    }

    // ── file_metadata ───────────────────────────────────────────────────

    #[test]
    fn file_metadata_regular_file() {
        let content = "some content for metadata test";
        let (_temp_dir, env, _file_path) = setup_env_with_file("meta.txt", content);
        let metadata = env.file_metadata("meta.txt").expect("file_metadata failed");
        assert_eq!(metadata.size_bytes, content.len() as u64);
        assert!(!metadata.is_directory);
        assert!(metadata.is_readable);
        assert!(metadata.modified_at > 0);
    }

    #[test]
    fn file_metadata_directory() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let subdir = temp_dir.path().join("subdir");
        fs::create_dir(&subdir).expect("mkdir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let metadata = env.file_metadata("subdir").expect("file_metadata failed");
        assert!(metadata.is_directory);
    }

    #[test]
    fn file_metadata_nonexistent() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let result = env.file_metadata("no_such_file.txt");
        assert!(result.is_err());
    }

    // ── observe ─────────────────────────────────────────────────────────

    #[test]
    fn observe_returns_empty_for_m1() {
        let temp_dir =
            tempfile::TempDir::with_prefix("iskin_env_test").expect("failed to create temp dir");
        let env = Env::new(temp_dir.path().to_path_buf());
        let facts = env.observe().expect("observe failed");
        assert!(facts.is_empty());
    }
}
