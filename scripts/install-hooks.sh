#!/bin/bash
# Install the pre-push hook into the current repository.
#
# The hook is a thin wrapper that runs `scripts/check.sh` (the versioned
# validation script). The wrapper is written inline here, so this installer
# is self-contained and works on any repository / any checkout — it resolves
# the repo root via `git rev-parse`, not by relative path.
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
HOOKS_DIR="$REPO_ROOT/.git/hooks"

cat > "$HOOKS_DIR/pre-push" <<'EOF'
#!/bin/bash
# Pre-push hook — thin wrapper.
# The real checks live in scripts/check.sh so they are versioned with the
# repository (single source of truth), not duplicated inline in .git/hooks.
set -euo pipefail

REPO_ROOT="$(git rev-parse --show-toplevel)"
exec bash "$REPO_ROOT/scripts/check.sh"
EOF

chmod +x "$HOOKS_DIR/pre-push"
echo "✓ pre-push hook installed into $HOOKS_DIR"
