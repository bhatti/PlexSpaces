#!/bin/bash
#
# pre-commit.sh - run the full pre-commit gate through make: `make pre-commit` (format check,
# clippy and proto lint, the whole test suite) and the security audit. Slow (minutes); not for
# iteration (use targeted `cargo check -p` / `cargo test -p` then).
#
# Usage:   scripts/pre-commit.sh                    (from the repository root)
# Example: scripts/pre-commit.sh
# Note:    the format step only checks (`make fmt-check`); `make fmt` rewrites files.

set -euo pipefail

echo "🔍 Running pre-commit checks..."

# Format check, clippy, proto lint and the whole test suite
make pre-commit

# Check for security issues
echo "🔒 Running security audit..."
make audit

echo "✅ All pre-commit checks passed!"
