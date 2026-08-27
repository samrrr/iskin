/// Dummy lib. This crate exists only for its build.rs -- it compiles the
/// TypeScript frontend into its own `OUT_DIR` and publishes the content-hashed
/// assets next to the built executable, as `target/<profile>/webui/`. The
/// `iskin` binary serves that directory from disk at runtime (not embedded), so
/// the EXE does not need to re-link when only webui sources change.
pub fn unused_marker() {}
