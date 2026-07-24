# Configuration Strategy

Date: 2026-07-24.
Status: simplified — config is static constants, immutable, thread-safe.

## Principle

Configuration is loaded once in `main()`, placed into **`const`/`static`
constants**, and never mutated. This guarantees thread safety by
construction — any thread can read any config value in parallel without
locks, without `Arc`, without `LazyLock`.

## What Lives Where

| File | Contents | Mutable? |
|---|---|---|
| `bin/folders-config.json` | `storage_path`, `workspace_path` | No (shipped with app) |
| `storage/config/api.json` | `provider`, `api_key` | No (shipped with app) |
| `storage/config/config.json.user` | Optional user override for `api_key` | User-editable |

## Loading Sequence

```
main()
  │
  ├─ 1. Read bin/folders-config.json
  │     → resolve storage_path, workspace_path
  │
  ├─ 2. Read storage/config/api.json
  │     → merge storage/config/config.json.user on top (if exists)
  │     → extract api_key, provider
  │
  ├─ 3. Store all values in static constants
  │
  └─ 4. Launch orchestrator — no config passing needed
```

## Thread Safety

All config values are **`&'static str`** or primitive constants.
No `Mutex`, no `Arc`, no `LazyLock`, no `RwLock`. Thread safety
is guaranteed by the compiler — immutable data needs no
synchronization.

```rust
// crates/iskin/src/main.rs

/// Resolved at startup from bin/folders-config.json.
static STORAGE_ROOT: &str = "/app/storage";
static WORKSPACE_ROOT: &str = "/app/workspace";

/// From storage/config/api.json (+ config.json.user merge).
static API_PROVIDER: &str = "deepseek";
static API_KEY: &str = "sk-...";
```

Any crate, any thread, any depth of call stack — reads freely:

```rust
let sessions_dir = format!("{}/state/sessions", STORAGE_ROOT);
```

## Testing

Unit tests don't touch config — they use `only_ram` sessions
(see [testing.md](testing.md)).

Integration tests pass `--config <override-path>` on the CLI
to point at a temporary `folders-config.json` with test
directories. The test harness writes the override file before
launching IskIn.

## Migration from Old Model

| Old (D5, hybrid) | New |
|---|---|
| `config.json` (workspace/layers/limits) | `bin/folders-config.json` + `storage/config/api.json` |
| `WorkspacePaths` (4 fields) | `STORAGE_ROOT`, `WORKSPACE_ROOT` (2 paths) |
| `AllLayerSettings` (5 layers) | Not yet specified |
| `LazyLock<WorkspacePaths>` / `Mutex` | `static` constants |
| `iskin_config::paths()` | Direct `STORAGE_ROOT` access |
| `force_init_paths` / `force_reset_paths` | Not needed — unit tests are `only_ram` |
| `PathGuard` | Not needed |
| CLI `--workspace --config --port` | `--config` (folders-config.json override) |
