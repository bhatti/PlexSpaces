#!/usr/bin/env bash
# Build the durable journal ledger WASM component (Go/TinyGo)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
WIT_DIR="$REPO_ROOT/wit/plexspaces-actor"
OUTPUT_DIR="$REPO_ROOT/target/examples/go/durable_journal"
OUTPUT_WASM="$OUTPUT_DIR/ledger_actor.wasm"
mkdir -p "$OUTPUT_DIR"

cd "$SCRIPT_DIR"

echo "Building durable journal ledger (Go)."

if ! command -v tinygo &>/dev/null; then
    echo "ERROR: tinygo not found. Install: brew tap tinygo-org/tools && brew install tinygo"
    exit 1
fi
if ! command -v wasm-tools &>/dev/null; then
    echo "ERROR: wasm-tools not found. Install: cargo install wasm-tools"
    exit 1
fi

# Support Go 1.26+ with TinyGo (TinyGo checks GOTOOLCHAIN for compatibility)
export GOTOOLCHAIN=go1.25.5
# Locate wasm-opt (required by TinyGo); fall back to the copy bundled with jco
if ! command -v wasm-opt &>/dev/null; then
  _JCO_WASMOPT="$(npm root -g 2>/dev/null)/@bytecodealliance/jco/node_modules/binaryen/bin/wasm-opt"
  if [ -f "$_JCO_WASMOPT" ]; then
    export WASMOPT="$_JCO_WASMOPT"
  else
    echo "ERROR: wasm-opt not found. Install binaryen: brew install binaryen"
    exit 1
  fi
fi

ADAPTER=""
for candidate in \
    "$(npm root -g 2>/dev/null)/@bytecodealliance/jco/lib/wasi_snapshot_preview1.reactor.wasm" \
    "$REPO_ROOT/examples/typescript/apps/migrating_temporal/node_modules/@bytecodealliance/jco/lib/wasi_snapshot_preview1.reactor.wasm"; do
    if [ -f "$candidate" ]; then
        ADAPTER="$candidate"
        break
    fi
done
if [ -z "$ADAPTER" ]; then
    echo "ERROR: WASI adapter not found. Install jco or run a TypeScript example build first."
    exit 1
fi

go mod tidy
# Write the WASM state snapshot code (a WASM instance is replaced after every message,
# so an actor keeps its fields only through MarshalStateWASM/UnmarshalStateWASM).
go run github.com/bhatti/PlexSpaces/sdks/go/cmd/plexspaces-statefile
tinygo build -target=wasi -o ledger_core.wasm .
wasm-tools component embed "$WIT_DIR" -w actor-world ledger_core.wasm -o ledger_embedded.wasm
wasm-tools component new ledger_embedded.wasm --adapt "wasi_snapshot_preview1=$ADAPTER" -o "$OUTPUT_WASM"
rm -f ledger_core.wasm ledger_embedded.wasm

echo "  ✓ $OUTPUT_WASM ($(ls -lh "$OUTPUT_WASM" | awk '{print $5}'))"
echo "Run ./test.sh [HTTP_PORT] to deploy and test."
