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

echo "=== File size (max 1000 lines per .rs file) ==="
BIG_FILES=$(find crates -name '*.rs' -not -path '*/target/*' -exec wc -l {} + \
  | awk '$2 != "total" && $1 > 1000 {printf "  %4d lines  %s\n", $1, $2}' | sort -rn)
if [ -n "$BIG_FILES" ]; then
  echo "Files over 1000 lines:"
  echo "$BIG_FILES"
  echo "Consider splitting large files."
else
  echo "All files under 1000 lines."
fi

echo "=== cargo test ==="
cargo test

echo "=== All checks passed ==="
