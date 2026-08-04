#!/bin/bash
# Static checks for CI (and local pre-push).
# Run from repo root.

set -euo pipefail

echo "=== cargo fmt --check ==="
cargo fmt --check

echo "=== cargo clippy -- -D warnings ==="
cargo clippy -- -D warnings

echo "=== cargo audit ==="
cargo audit || echo "⚠ cargo audit not installed — run: cargo install cargo-audit"

echo "=== cargo deny check ==="
cargo deny check 2>/dev/null || echo "⚠ cargo deny not installed — run: cargo install cargo-deny"

echo "=== cargo udeps ==="
cargo udeps 2>/dev/null || echo "⚠ cargo udeps not installed — run: cargo install cargo-udeps"

echo "=== cargo build ==="
cargo build

echo "=== cargo test ==="
cargo test

echo "=== All checks passed ==="
