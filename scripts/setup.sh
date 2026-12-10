#!/bin/bash
#
# setup.sh - one-time development setup: make scripts/*.sh executable, then `make setup`
# (tools, generated protobuf code, build) and `make test`. Slow on a first run.
#
# Usage:   scripts/setup.sh                         (from the repository root, where Cargo.toml is)
# Example: ./scripts/setup.sh && make help
# Prerequisites: the Rust toolchain and the tools `make install-tools` expects.

set -euo pipefail

echo "🚀 Setting up PlexSpaces Framework development environment"

# Check if we're in the right directory
if [[ ! -f "Cargo.toml" ]]; then
    echo "❌ Error: Cargo.toml not found. Please run this script from the project root."
    exit 1
fi

# Make scripts executable
chmod +x scripts/*.sh

# Tools, generated code and the build
echo "📦 Setting up (tools, protobuf code, build)..."
make setup

# Run tests to make sure everything works
echo "🧪 Running tests..."
make test

echo "✅ Setup completed successfully!"
echo ""
echo "🎯 Next steps:"
echo "  • Run 'make watch' to rebuild on file changes"
echo "  • Run 'make help' to see all available commands"
echo "  • Check docs/ directory for generated documentation"

