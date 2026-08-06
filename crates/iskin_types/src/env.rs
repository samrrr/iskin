//! Environment types -- file entries, metadata, and related structures.
//! Used by `iskin_env` to describe the filesystem and consumed by other crates.

use serde::{Deserialize, Serialize};

/// A single entry in a directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// File or directory name (last component of the path).
    pub name: String,
    /// Path relative to the workspace root.
    pub path: String,
    /// Whether this entry is a directory.
    pub is_directory: bool,
    /// Size in bytes.
    pub size_bytes: u64,
}

/// Metadata for a single file or directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMetadata {
    /// Size in bytes.
    pub size_bytes: u64,
    /// Last modification time, seconds since Unix epoch.
    pub modified_at: u64,
    /// Whether the path is a directory.
    pub is_directory: bool,
    /// Whether the file is readable by the current process.
    pub is_readable: bool,
}
