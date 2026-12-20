#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Embedded Rust versus WASM guests (Rust, Python, Go, TypeScript): the same ask scenario on every
# language, then one markdown table of throughput, latency, memory and CPU per request.
#
# USAGE:
#   load-test/scripts/wasm_vs_embedded.sh [--langs "rust-embedded rust-wasm go typescript python"]
#                                         [--scenario wasm-matrix] [--vus 10]
#
# Run it on Linux (the container of load-test/Dockerfile.bench is the reference environment):
# macOS has no copy-on-write memory images, so it overstates WASM memory about 2.7 times.
# `run.sh --start-server` wipes the HOME state of the node it starts, so this script gives every
# run a scratch HOME and never touches yours.
#
# Per-actor memory (RSS and cgroup) and spawn latency are not an HTTP scenario; run
#   WASM_FOOTPRINT_GUEST=rust   cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint
#   WASM_FOOTPRINT_GUEST=python cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint
# next to this table (see docs/wasm-performance.md).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
LANGS="rust-embedded rust-wasm go typescript python"
SCENARIO="wasm-matrix"
VUS="10"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --langs) LANGS="$2"; shift 2 ;;
    --scenario) SCENARIO="$2"; shift 2 ;;
    --vus) VUS="$2"; shift 2 ;;
    -h|--help) sed -n '2,19p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

DATA_DIR="$REPO_ROOT/load-test-data"
SCENARIO_FILE="$REPO_ROOT/load-test/scenarios/$SCENARIO.yaml"

# The table shows one VU step, so it must be a step the scenario runs.
if [[ -f "$SCENARIO_FILE" ]]; then
  steps="$(sed -n 's/^vus:[[:space:]]*//p' "$SCENARIO_FILE" | head -n 1)"
  if [[ -n "$steps" && ",${steps// /}," != *",$VUS,"* ]]; then
    echo "--vus $VUS is not a step of $SCENARIO (it runs: $steps)" >&2
    exit 2
  fi
fi

# A scratch HOME keeps run.sh's server state (it wipes ~/plexspaces) away from yours; the
# toolchains keep their real homes so cargo, rustup, Go and npm still find their caches.
REAL_HOME="$HOME"
SCRATCH_HOME="$(mktemp -d)"
trap 'rm -rf "$SCRATCH_HOME"' EXIT
export CARGO_HOME="${CARGO_HOME:-$REAL_HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$REAL_HOME/.rustup}"
export GOPATH="${GOPATH:-$REAL_HOME/go}"
export GOCACHE="${GOCACHE:-$REAL_HOME/.cache/go-build}"
export npm_config_cache="${npm_config_cache:-$REAL_HOME/.npm}"
export PLEXSPACES_VENV="${PLEXSPACES_VENV:-$REAL_HOME/venv}"

# Fail now, with every missing tool listed, instead of minutes into the third language.
# shellcheck disable=SC2086
"$SCRIPT_DIR/check_toolchains.sh" $LANGS >&2 || exit 1

runs=()
for lang in $LANGS; do
  echo ">> $lang: $SCENARIO" >&2
  log="$(mktemp)"
  HOME="$SCRATCH_HOME" "$REPO_ROOT/load-test/k6/run.sh"     --lang "$lang" --scenario "$SCENARIO" --start-server --no-auth 2>&1 | tee "$log" >&2
  # run.sh prints "Run ID: <id>" in its banner; that id names the run directory.
  run_id="$(sed -n 's/.*Run ID:[[:space:]]*\([0-9-]*\).*/\1/p' "$log" | head -n 1)"
  rm -f "$log"
  if [[ -z "$run_id" || ! -d "$DATA_DIR/$run_id" ]]; then
    echo "run of $lang did not report a run directory" >&2
    exit 1
  fi
  # run.sh skips a language whose build or deploy failed and still exits 0; no report means no result.
  if [[ ! -f "$DATA_DIR/$run_id/report.md" ]]; then
    echo "run of $lang produced no report (its build or deploy failed; see the output above)" >&2
    exit 1
  fi
  runs+=("$lang=$DATA_DIR/$run_id")
done

echo
echo "### $SCENARIO at $VUS VUs"
echo
python3 "$SCRIPT_DIR/summarize_matrix.py" "$VUS" "${runs[@]}"
