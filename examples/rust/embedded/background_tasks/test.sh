#!/bin/bash
# Test script for the Background Tasks example.
# Builds the example, runs it, and requires every step to report success; any failure exits 1.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_TARGET="${SCRIPT_DIR}/../../../../target"
export CARGO_TARGET_DIR="${WORKSPACE_TARGET}"
cd "$SCRIPT_DIR"

if ! command -v cargo &> /dev/null; then
    echo "ERROR: cargo not found" >&2
    exit 1
fi

echo "Building background_tasks (shared target, debug)..."
cargo build

OUTPUT_FILE="$(mktemp)"
trap 'rm -f "$OUTPUT_FILE"' EXIT

echo "Running background_tasks..."
# The example exits by itself after its last assertion; the timeout only guards a hang.
if ! timeout 120s "${WORKSPACE_TARGET}/debug/background_tasks" > "$OUTPUT_FILE" 2>&1; then
    cat "$OUTPUT_FILE"
    echo "FAIL: the example exited with an error" >&2
    exit 1
fi

for marker in \
    "Task service ready" \
    "task succeeded: \"QUARTERLY REPORT\"" \
    "idempotent submit returned the same task" \
    "task cancelled before it started" \
    "Background Tasks example completed"; do
    if ! grep -q "$marker" "$OUTPUT_FILE"; then
        cat "$OUTPUT_FILE"
        echo "FAIL: missing '$marker'" >&2
        exit 1
    fi
done

if grep -E " (ERROR|WARN) " "$OUTPUT_FILE" | grep -v "JWT key\|Blob service unavailable"; then
    echo "FAIL: unexpected ERROR or WARN lines in the output" >&2
    exit 1
fi

echo "PASS: background tasks example"
