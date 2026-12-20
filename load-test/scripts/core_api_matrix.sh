#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Core actor APIs, embedded Rust versus WASM guests (Rust, Go, TypeScript, Python), in one report:
#
#   1. ask   (request-reply)       req/s, p50, p99, server RSS, CPU per request   (HTTP, k6)
#   2. tell  (fire-and-forget)     the same columns                               (HTTP, k6)
#   3. spawn and memory per actor  spawn time, RSS and physical memory per actor,
#                                  warm message latency                           (in-process)
#   4. embedded Rust, in-process   bytes per actor, spawn time, tell and ask latency (actor_bench)
#
# USAGE:
#   load-test/scripts/core_api_matrix.sh [--langs "rust-embedded rust-wasm go typescript python"]
#                                        [--vus 10] [--actors 200]
#
# Run it on Linux (load-test/Dockerfile.bench is the reference environment); on macOS it works
# but overstates WASM memory about 2.7 times. One cargo job at a time; the whole run takes
# roughly 10 minutes per language.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
LANGS="rust-embedded rust-wasm go typescript python"
VUS="10"
ACTORS="200"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --langs) LANGS="$2"; shift 2 ;;
    --vus) VUS="$2"; shift 2 ;;
    --actors) ACTORS="$2"; shift 2 ;;
    -h|--help) sed -n '2,16p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

# shellcheck disable=SC2086
"$SCRIPT_DIR/check_toolchains.sh" $LANGS >&2 || exit 1

# Where each guest's built perf_actor component lands (load-test/build.sh).
guest_module() {
  case "$1" in
    rust-wasm) echo "$REPO_ROOT/target/load-test/rust/perf_actor/perf_actor.wasm" ;;
    go) echo "$REPO_ROOT/target/load-test/go/perf_actor/perf_actor.wasm" ;;
    typescript) echo "$REPO_ROOT/target/load-test/typescript/perf_actor/perf_actor.wasm" ;;
    python) echo "$REPO_ROOT/load-test/apps/python/apps/perf_actor/perf_actor.wasm" ;;
  esac
}

echo "## Core actor APIs: embedded Rust versus WASM"
echo
echo "### Ask (request-reply) at $VUS VUs"
echo
"$SCRIPT_DIR/wasm_vs_embedded.sh" --langs "$LANGS" --scenario wasm-matrix --vus "$VUS" | grep '^|'
echo
echo "### Tell (fire-and-forget) at $VUS VUs"
echo
"$SCRIPT_DIR/wasm_vs_embedded.sh" --langs "$LANGS" --scenario wasm-tell --vus "$VUS" | grep '^|'
echo
echo "### Spawn, memory per actor and warm message latency ($ACTORS actors per guest, in-process)"
echo
echo '```text'
for lang in $LANGS; do
  [[ "$lang" == "rust-embedded" ]] && continue
  bash "$REPO_ROOT/load-test/build.sh" "$lang" >&2
  module="$(guest_module "$lang")"
  [[ -f "$module" ]] || { echo "no built guest for $lang at $module" >&2; exit 1; }
  WASM_FOOTPRINT_MODULE="$module" WASM_FOOTPRINT_LABEL="$lang" WASM_FOOTPRINT_ACTORS="$ACTORS" \
    cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint 2>/dev/null | grep "actors="
done
echo '```'
echo
echo "### Embedded Rust, in-process (bytes per actor, spawn, tell and ask latency)"
echo
echo '```text'
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
CARGO_TARGET_DIR="$REPO_ROOT/target" cargo build --release --manifest-path "$REPO_ROOT/load-test/apps/rust/embedded/actor_bench/Cargo.toml" >&2
( cd "$scratch" && PLEXSPACES_DISABLE_AUTH=1 "$REPO_ROOT/target/release/actor_bench" \
    --sections footprint,tell,ask --messages 20000 --actors 1000,10000 --max-rss-mb 2000 --out "$scratch/bench.json" 2>/dev/null )
echo '```'
