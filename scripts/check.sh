#!/bin/bash
# Static checks for CI (and local pre-push).
# Run from repo root.

set -euo pipefail

echo "=== cargo fmt --check ==="
cargo fmt --check

echo "=== cargo clippy -- -D warnings ==="
cargo clippy -- -D warnings

echo "=== cargo build ==="
cargo build

echo "=== cargo test ==="
cargo test

echo "=== All checks passed ==="
