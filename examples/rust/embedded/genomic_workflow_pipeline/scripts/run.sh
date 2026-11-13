#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# run.sh - build (release) and run the pipeline once, with a 60 s timeout.
#
# Usage:   ./scripts/run.sh [NUM_READS]        (default 1000)
# Example: ./scripts/run.sh 5000
# Prerequisites: a Rust toolchain. Uses in-memory workflow storage (no --storage flag).

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
EXAMPLE_DIR="$(dirname "$SCRIPT_DIR")"

cd "$EXAMPLE_DIR"

# Parse arguments
NUM_READS="${1:-1000}"

echo "╔════════════════════════════════════════════════════════════╗"
echo "║     Genomic Workflow Pipeline Example                      ║"
echo "╚════════════════════════════════════════════════════════════╝"
echo
echo "Configuration:"
echo "  Number of reads: $NUM_READS"
echo

# Build if needed
if [ ! -f "target/release/genomic-workflow-pipeline" ]; then
    echo "Building example..."
    cargo build --release
    echo
fi

# Run the example
echo "Running pipeline..."
timeout 60 cargo run --release -- "$NUM_READS" || {
    echo "⚠ Example timed out or failed"
    exit 1
}

echo
echo "✓ Example completed successfully"
echo

