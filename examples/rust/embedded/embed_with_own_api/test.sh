#!/bin/bash
# Builds and runs the embed example; it asserts its own results and prints a completion line.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"
export CARGO_TARGET_DIR="${SCRIPT_DIR}/../../../../target"

echo "Building embed_with_own_api (shared target)..."
cargo build

OUTPUT_FILE=$(mktemp)
trap 'rm -f "$OUTPUT_FILE"' EXIT
timeout 60s "${CARGO_TARGET_DIR}/debug/embed_with_own_api" 2>&1 | tee "$OUTPUT_FILE"

for expected in "Actor spawned" "Application API listening" "History from the application's database" "Embed example completed"; do
  if ! grep -q "$expected" "$OUTPUT_FILE"; then
    echo "FAIL: missing output: $expected"
    exit 1
  fi
done
echo "PASS: embed_with_own_api"
