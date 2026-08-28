# Testing

IsIn has exactly three test types.

## Type 1 — Unit tests

```bash
cargo test --lib
```

Tests individual functions, types, parsers, and logic. No binary, no LLM,
no I/O except temp files when the code under test IS filesystem logic
(e.g. `iskin_env`, `iskin_session` persistence).

**Rule: unit tests must not write to project directories.** If a test
creates files in `storage/`, `data/`, or any path resolved through
`iskin_config::storage_path()` — it is NOT a unit test. Move it to the
crate's `tests/` dir (`iskin_executable` for binary-spawning tests,
`iskin_logger` for logger tests).

`tempfile::TempDir` is acceptable because it auto-cleans and never
touches project state.

Examples:
- `iskin_llm::test_parse_response_with_reasoning_content`
- `iskin_session::test_push_and_persist_writes_message_immediately`
- `iskin_types::tool::registry::test_stage4_type_mismatch_string`

## Type 2 — Integration tests (no LLM)

```bash
cargo test -p integration-test -p iskin_session -p iskin_tools
```

Starts the real `iskin` binary, connects via WebSocket, and verifies:
- Binary starts and binds a port
- Session is created
- User messages appear in the transcript immediately
- Port conflict is handled correctly (exit code 1)

Uses a mock HTTP server to simulate the DeepSeek API when needed
(`mock_stage0_flow.rs`). No real API tokens consumed.

Examples:
- `integration-test/smoke_test.rs` — binary starts, dialogue session created
- `integration-test/port_conflict.rs` — occupied port → immediate failure
- `integration-test/mock_stage0_flow.rs` — full 3-turn dialogue with mock LLM
  (the mock speaks SSE, because the client always streams)
- `integration-test/logger_integration.rs` — per-run log file
- `iskin_session/runner.rs` — one-shot runner: idle sessions stay quiet,
  `send_message` spawns exactly one runner, terminal tools fire `on_complete`
- `iskin_session/persist.rs`, `thinking.rs` — transcript persistence, reasoning
- `iskin_tools/confinement.rs` — the file tools accept workspace/storage paths
  and refuse escapes

**Note:** `mock_stage0_flow.rs` and `smoke_test.rs` spawn `target/debug/iskin`.
`cargo test` does not rebuild it, so run `cargo build` first (this is what
`scripts/check.sh` does) — a stale binary fails in confusing ways.

## Type 3 — Integration tests (with LLM)

```bash
cargo test -p integration-test-with-llm -- --ignored
```

Full pipeline with a real DeepSeek API key. Sends messages, waits for real
LLM responses, verifies plan.md is written. Slow (minutes), consumes tokens,
**only run manually**.

Requires `crates/integration-test-with-llm/test_data/storage/config/api.json`
with a valid API key.

Examples:
- `stage0_integration.rs` — full Stage 0 dialogue flow with real LLM

## Quick reference

| Type | Command | Needs key | CI |
|---|---|---|---|
| 1 — Unit | `cargo test --lib` | No | ✅ |
| 2 — Integration (no LLM) | `cargo test -p integration-test -p iskin_session -p iskin_tools` | No | ✅ |
| 3 — Integration (LLM) | `cargo test -p integration-test-with-llm -- --ignored` | Yes | ❌ |

## Batch files (Windows)

```
test_unit.bat              — Type 1 only
test_integration.bat       — Type 2 only
test_integration_llm.bat   — Type 3 only
build_and_run_test.bat     — Build + Types 1 + 2 + clippy
```
