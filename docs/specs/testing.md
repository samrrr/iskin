# Testing Strategy

Status: decided 2026-07-24.

## Unit Tests

Unit tests **never touch the filesystem**. No disk IO, no temp
directories, no config files, no session persistence. Everything
runs in memory.

### Session `only_ram` Flag

Sessions accept a creation flag:

```rust
pub struct SessionConfig {
    /// When `true`, the session never writes transcripts to disk.
    /// Flush and compaction are no-ops. Used by unit tests.
    pub only_ram: bool,
}
```

When `only_ram` is set:
- `transcript.flush()` is a no-op — nothing written to `storage/state/sessions/`.
- `compaction` is a no-op — no transcript files created.
- `session_registry` is not consulted — no disk IO at all.

This eliminates the need for `PathsGuard`, `force_init_paths`, and the
global `Mutex<Option<WorkspacePaths>>` in unit tests. Every test crate
is fully self-contained.

### What Unit Tests Cover

- Logic: state machines, parsers, validators, tool routing
- Transcript: message push, render, chunking (in-memory)
- LLM: prompt formatting, response parsing (with mock callers)
- Session: step function, escalation, resume (with `only_ram`)

### What Unit Tests Do NOT Do

- Read or write files
- Read config files from disk
- Create temp directories
- Require `iskin_config::force_init_paths`

## Integration Tests

Integration tests **do touch the filesystem**. They exercise the full
pipeline: config loading, session persistence, plan file IO, workspace
operations.

### Config Override

Integration tests accept a **path to a config file** as an argument.
This config file overrides paths to point at temporary directories:

```
$ iskin test integration \
    --config /tmp/iskin-test/iskin-test-config.json
```

The test config file overrides `folders-config.json`:

```json
{
  "storage_path": "/tmp/iskin-test/storage",
  "workspace_path": "/tmp/iskin-test/workspace"
}
```

The test harness:
1. Creates temp directories for `storage/` and `workspace/`.
2. Writes a temporary config file pointing at them.
3. Launches IskIn with `--config <path>`.
4. Runs the test scenario.
5. Cleans up temp directories.

### What Integration Tests Cover

- Full orchestrator run with real LLM (or cached) end-to-end
- Session persistence and resume from disk
- Plan stage transitions with real file IO
- Workspace file operations (read, write, edit, delete)
- Config loading and validation
- Startup failure modes (missing config, bad JSON)

### Cached LLM Calls

Integration tests share the **same LLM cache** across runs:

```
storage/state/history/llm_cache/deepseek/
```

The cache path is resolved from the test config, not from a process-global
static. Tests never call the real API — they hit the cache, which is
pre-populated or shared from previous runs.

## Comparison: Old vs New

| Aspect | Old (PathsGuard) | New (only_ram + --config) |
|---|---|---|
| Unit test disk IO | Yes — temp dirs, PathsGuard | None — `only_ram` flag |
| Global state in tests | `Mutex<Option<WorkspacePaths>>` | None |
| Test parallelism | Serialised by `PATH_LOCK` | Fully parallel |
| Integration test config | Hardcoded WorkspacePaths | `--config` CLI argument |
| `iskin_config` crate in tests | Required | Not needed for unit tests |
| `force_init_paths` | Required | Removed |
| `force_reset_paths` | Required | Removed |
| `PathsGuard` | Required | Removed |
