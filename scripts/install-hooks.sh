#!/bin/bash
# Install git hooks from scripts/ into .git/hooks/
set -e

HOOKS_DIR="$(cd "$(dirname "$0")" && pwd)"
GIT_DIR="$(cd "$HOOKS_DIR/.." && pwd)/.git/hooks"

for hook in "$HOOKS_DIR"/*; do
    name=$(basename "$hook")
    # Skip self and non-executable files
    if [ "$name" = "$(basename "$0")" ]; then continue; fi
    if [ ! -x "$hook" ]; then continue; fi

    cp "$hook" "$GIT_DIR/$name"
    chmod +x "$GIT_DIR/$name"
    echo "  ✓ $name"
done

echo "Hooks installed into $GIT_DIR"
