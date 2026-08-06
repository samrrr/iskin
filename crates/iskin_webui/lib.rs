/// Dummy lib. This crate exists only for its build.rs -- it compiles the
/// TypeScript frontend into `webui/dist/` and content-hashes static assets
/// so browsers never serve stale files. The web UI files are served by the
/// `iskin` binary at runtime from disk (not embedded), so the EXE does not
/// need to re-link when only webui sources change.
pub fn unused_marker() {}
