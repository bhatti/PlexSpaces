#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# PlexSpaces Load Test Runner
#
# USAGE:
#   ./load-test/k6/run.sh [OPTIONS]
#
# Every run is one scenario on one language:
#   ./load-test/k6/run.sh --lang rust-embedded --scenario smoke --start-server --no-auth
#   ./load-test/k6/run.sh --list-scenarios
# Scenarios are files in load-test/scenarios/ (what to run: operation, actor kinds, VUs, duration,
# handler work, memory limit); see load-test/README.md.
#
# OPTIONS:
#   --lang   LANG        REQUIRED. rust-embedded | rust-wasm | go | typescript | python
#   --scenario NAME      REQUIRED. A file name in load-test/scenarios/ (without .yaml)
#   --list-scenarios     Print the scenarios and exit
#   --start-server       Build and start the servers the language needs, deploy its WASM app, stop
#                        them on exit. rust-embedded starts only its own actor server; the WASM
#                        languages also start the main PlexSpaces server. Without it, the servers
#                        must already be running (--port / --embedded-port).
#   --no-auth            Run without JWT auth (servers started with PLEXSPACES_DISABLE_AUTH=1)
#   --port   PORT        Main server HTTP port (default: 8091)
#   --embedded-port P    Embedded actor port (default: 8092)
#   --mem-limit MB       Memory budget of the whole run: servers, k6 and the benchmark together
#                        (default 8192; the watchdog kills the run above it)
#   --no-footprint       Skip the short actor/mailbox footprint measurement that precedes every scenario
#   --allow-memory-pressure  Silence the warning shown when swap is already above 80%
#   --cpus N             CPU budget of the whole run (default 8): the server gets N-2 worker
#                        threads and k6 gets 2; a watchdog kills the run above N cores
#   --warm-count N       Pre-warmed actors per kind for the embedded actor (default: 10)
#   --profile            Capture CPU flamegraphs every --profile-interval seconds
#   --profile-interval N Seconds between flamegraph captures (default: 30)
#   --no-deploy          Skip WASM actor deployment
#   --max-wasm-instances N  Cap the virtual actor pool for WASM languages (default: 3)
#   --concurrency N      Parallel workers for the Node.js capacity scripts (default: 200)
#   --repeat N           Run the whole scenario N times (default 1, at most 20) into rep-1 .. rep-N,
#                        each a complete run directory; the report shows each metric's median and
#                        spread, and compare.sh tests significance when both sides have N >= 3
#   --help               Show this message
#
# A run writes load-test-data/<run-id>/: report.html (open in a browser: charts, scalability
# curves, cost per actor), report.md and report.txt (the same numbers as text), raw k6
# results, metrics.csv (RSS and CPU), server.log, and bench.json for in-process scenarios.

set -euo pipefail

# Raise fd limit so all child processes (node ws_capacity, k6) can open
# tens of thousands of sockets. macOS default soft limit is 256.
# On macOS the launchd hard limit is "unlimited" but the per-process hard cap
# is kern.maxfilesperproc (default 10240). Raise both the OS limit and shell limit.
if [[ "$(uname)" == "Darwin" ]]; then
  # Raise the launchctl maxfiles limit for this session (requires no special privileges).
  launchctl limit maxfiles 200000 200000 2>/dev/null || true
fi
ulimit -n 200000 2>/dev/null || ulimit -n 65536 2>/dev/null || true

# Stops every process this script started (k6, node capacity scripts, the benchmark, the
# profiler): on Ctrl-C, on `kill`, and on normal exit. Processes of other programs are untouched.
stop_load_generators() {
  local pids; pids="$(pgrep -P $$ 2>/dev/null || true)"
  [ -z "$pids" ] && return 0
  local pid child
  for pid in $pids; do
    for child in $(pgrep -P "$pid" 2>/dev/null || true); do kill -TERM "$child" 2>/dev/null || true; done
    kill -TERM "$pid" 2>/dev/null || true
  done
}
_FD_LIMIT="$(ulimit -n)"
echo "  fd limit: ${_FD_LIMIT} (needed: 200000 for ws_capacity)"
if [[ "$_FD_LIMIT" -lt 10000 ]] 2>/dev/null; then
  echo "  WARNING: fd limit ${_FD_LIMIT} is too low for ws_capacity tests."
  echo "  Run: sudo launchctl limit maxfiles 200000 200000 && ulimit -n 200000"
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
LOAD_TEST_DIR="$REPO_ROOT/load-test"
SCENARIOS_DIR="$SCRIPT_DIR/scenarios"
SCRIPTS_DIR="$LOAD_TEST_DIR/scripts"

# ─── Defaults ────────────────────────────────────────────────────────────────
TARGET_LANG=""
SCENARIO=""
LIST_SCENARIOS=0
HTTP_PORT=8091
EMBEDDED_PORT=8092
MEM_LIMIT_OVERRIDE=""
CPUS=8
ALLOW_MEMORY_PRESSURE=0
NO_FOOTPRINT=0           # 1 = skip the short actor/mailbox footprint measurement before the scenario
START_SERVER=0           # 1 = build+start both servers (embedded + main WASM), deploy apps, stop on exit
WARM_COUNT=10
PROFILE=0
PROFILE_INTERVAL=30
PROFILE_MAX_CAPTURES=4    # hard cap: at most this many flamegraphs per run
NO_DEPLOY=0
NO_AUTH=0
MAX_WASM_INSTANCES=3
RUN_ID="$(date +%Y%m%d-%H%M%S)"
MANAGED_SERVER_PID=""
MANAGED_MAIN_PID=""
NODE_CONCURRENCY="${NODE_CONCURRENCY:-200}"   # parallel workers for Node.js capacity scripts
REPEAT=1                  # --repeat N: whole-scenario repetitions, each in rep-<i>/

# ─── Parse args ──────────────────────────────────────────────────────────────
while [[ $# -gt 0 ]]; do
  case "$1" in
    --scenario)       SCENARIO="$2";        shift 2 ;;
    --list-scenarios) LIST_SCENARIOS=1;     shift   ;;
    --lang)           TARGET_LANG="$2";            shift 2 ;;
    --port)           HTTP_PORT="$2";       shift 2 ;;
    --embedded-port)  EMBEDDED_PORT="$2";   shift 2 ;;
    --mem-limit)      MEM_LIMIT_OVERRIDE="$2"; shift 2 ;;
    --cpus)           CPUS="$2"; shift 2 ;;
    --allow-memory-pressure) ALLOW_MEMORY_PRESSURE=1; shift ;;
    --start-server)   START_SERVER=1;       shift   ;;
    --warm-count)     WARM_COUNT="$2";     shift 2 ;;
    --profile)        PROFILE=1;            shift   ;;
    --profile-interval) PROFILE_INTERVAL="$2"; shift 2 ;;
    --no-deploy)      NO_DEPLOY=1;          shift   ;;
    --no-auth)        NO_AUTH=1;            shift   ;;
    --no-footprint)   NO_FOOTPRINT=1;       shift   ;;
    --max-wasm-instances) MAX_WASM_INSTANCES="$2"; shift 2 ;;
    --concurrency)    NODE_CONCURRENCY="$2"; shift 2 ;;
    --repeat)         REPEAT="$2"; shift 2 ;;
    --help|-h)
      sed -n '3,/^set -euo/p' "$0" | grep '^#' | sed 's/^# *//'
      exit 0
      ;;
    *) echo "Unknown option: $1"; exit 1 ;;
  esac
done

# ─── Scenario ─────────────────────────────────────────────────────────────────
# The scenario file says what to run; --lang says on what. Both are required, and an invalid
# combination stops here, before anything is built or started.
SCENARIO_PY="$LOAD_TEST_DIR/scenarios/scenario.py"
if [ "$LIST_SCENARIOS" -eq 1 ]; then
  python3 -I "$SCENARIO_PY" --list
  exit 0
fi
if [ -z "$TARGET_LANG" ] || [ -z "$SCENARIO" ]; then
  echo "ERROR: --lang and --scenario are required (see --list-scenarios)"; exit 1
fi
SCENARIO_VARS="$(python3 -I "$SCENARIO_PY" "$SCENARIO" "$TARGET_LANG")" || exit 1
eval "$SCENARIO_VARS"
[ -n "$MEM_LIMIT_OVERRIDE" ] && MEM_LIMIT_MB="$MEM_LIMIT_OVERRIDE"
if ! [[ "$REPEAT" =~ ^[0-9]+$ ]] || [ "$REPEAT" -lt 1 ] || [ "$REPEAT" -gt 20 ]; then
  echo "ERROR: --repeat must be an integer from 1 to 20, got '$REPEAT'"; exit 1
fi

# Warn (never refuse) when swap is already heavily used: macOS keeps swap pages allocated long
# after the pressure is gone, so swap use alone is not a reason to block. Results taken on a
# swapping machine are less trustworthy, and collect.sh still kills the run if the test itself
# holds memory while swap grows. --allow-memory-pressure silences the warning.
if [ "$ALLOW_MEMORY_PRESSURE" -eq 0 ]; then
  if [ -r /proc/meminfo ]; then
    _swap="$(awk '/SwapTotal/{t=$2} /SwapFree/{f=$2} END{printf "%d %d", (t-f)/1024, t/1024}' /proc/meminfo)"
  else
    _swap="$(sysctl -n vm.swapusage 2>/dev/null | awk '{for(i=1;i<=NF;i++){if($i=="total")t=$(i+2); if($i=="used")u=$(i+2)} gsub("M","",t); gsub("M","",u); printf "%d %d", u, t}')"
  fi
  _swap_used="${_swap% *}"; _swap_total="${_swap#* }"
  if [ -n "$_swap_total" ] && [ "${_swap_total:-0}" -gt 0 ] && [ $(( _swap_used * 100 / _swap_total )) -ge 80 ]; then
    echo "WARN: swap is heavily used (${_swap_used} of ${_swap_total} MB); timings may be noisy."
  fi
fi

# CPU budget: the server under test and k6 share CPUS cores (k6 gets 2, the server the rest).
# actor_bench runs alone, so it gets them all. collect.sh kills the run above CPUS cores.
case "$CPUS" in ''|*[!0-9]*|0) echo "ERROR: --cpus must be a positive number"; exit 1 ;; esac
K6_THREADS=$(( CPUS > 2 ? 2 : 1 ))
SERVER_THREADS=$(( CPUS > K6_THREADS ? CPUS - K6_THREADS : 1 ))
export TOKIO_WORKER_THREADS="$SERVER_THREADS" PLEXSPACES_WORKER_THREADS="$SERVER_THREADS"
export GOMAXPROCS="$K6_THREADS" CPU_LIMIT_PCT=$(( CPUS * 100 ))

# ─── Derived paths ───────────────────────────────────────────────────────────
REPORT_DIR="$REPO_ROOT/load-test-data/$RUN_ID"
mkdir -p "$REPORT_DIR"
# What this run is, for the report.
python3 -I - "$REPORT_DIR/scenario.json" "$SCENARIO" "$TARGET_LANG" "$SCENARIO_DESCRIPTION" \
    op="$OP" actor="$ACTOR_KINDS" vus="$VUS" duration="$DURATION" work="$WORK_LIST" \
    mem_limit_mb="$MEM_LIMIT_MB" setup.cpus="$CPUS" setup.warm_count="$WARM_COUNT" \
    setup.server_threads="$SERVER_THREADS" setup.k6_threads="$K6_THREADS" \
    setup.max_virtual_pool="${PERF_MAX_VIRTUAL_POOL-0}" setup.auth="$([ "$NO_AUTH" -eq 1 ] && echo off || echo jwt)" \
    setup.host="$(uname -sm) / $(sysctl -n hw.ncpu 2>/dev/null || nproc) cores / $(( $(sysctl -n hw.memsize 2>/dev/null || echo 0) / 1073741824 )) GB" <<'PY'
import json, sys
path, scenario, lang, description, *pairs = sys.argv[1:]
params, setup = {}, {}
for pair in pairs:
    key, value = pair.split("=", 1)
    (setup if key.startswith("setup.") else params)[key.removeprefix("setup.")] = value
json.dump({"scenario": scenario, "lang": lang, "description": description, "params": params,
           "setup": setup}, open(path, "w"), indent=2)
PY

BASE_URL="http://localhost:$HTTP_PORT"
EMBEDDED_URL="http://localhost:$EMBEDDED_PORT"

# One language per run. rust-embedded is a native actor server of its own (own binary, own port);
# rust-wasm / go / typescript / python are deployed to the main PlexSpaces server.
RUN_LANGS="$TARGET_LANG"

echo "╔═══════════════════════════════════════════════════════════════╗"
echo "║        PlexSpaces Load Test Runner                            ║"
echo "╠═══════════════════════════════════════════════════════════════╣"
printf "║  Run ID:   %-51s║\n" "$RUN_ID"
printf "║  Scenario: %-51s║\n" "$SCENARIO"
printf "║  Lang:     %-51s║\n" "$TARGET_LANG"
printf "║  Load:     %-5s VUs × %-36s║\n" "$VUS" "$DURATION"
printf "║  Servers:  HTTP:%-6s  Embedded:%-6s              ║\n" "$HTTP_PORT" "$EMBEDDED_PORT"
printf "║  Mem limit:%-51s║\n" "${MEM_LIMIT_MB}MB (watchdog kills k6 if exceeded)"
printf "║  Output:   %-51s║\n" "$REPORT_DIR"
echo "╚═══════════════════════════════════════════════════════════════╝"

# ─── Managed servers (--start-server) ────────────────────────────────────────
# Starts both the embedded actor and the main WASM server (both in release mode),
# then deploys WASM apps. All processes are stopped on EXIT/INT/TERM.

# Send SIGTERM; if still alive after 3s, SIGKILL.
_stop_pid() {
  local pid="$1" name="$2"
  kill -0 "$pid" 2>/dev/null || return 0
  echo "  Stopping $name (PID $pid)..."
  kill "$pid" 2>/dev/null || true
  local i=0
  while [ $i -lt 6 ] && kill -0 "$pid" 2>/dev/null; do
    sleep 0.5; i=$((i+1))
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -9 "$pid" 2>/dev/null || true
  fi
}

stop_managed_server() {
  [ -n "$MANAGED_SERVER_PID" ] && _stop_pid "$MANAGED_SERVER_PID" "embedded actor"
  MANAGED_SERVER_PID=""
}

stop_managed_main_server() {
  [ -n "$MANAGED_MAIN_PID" ] && _stop_pid "$MANAGED_MAIN_PID" "main WASM server"
  MANAGED_MAIN_PID=""
}

# ─── Per-language isolated server lifecycle ───────────────────────────────────
# Wipe ~/plexspaces/*, start a fresh server for ONE language, deploy its app.
# Used by the per-language loop when START_SERVER=1.
_clean_plexspaces_state() {
  echo "  Clearing ~/plexspaces state for clean server start..."
  rm -rf "${HOME}/plexspaces/apps" 2>/dev/null || true
  local db_dir="${HOME}/plexspaces/db"
  rm -f "${db_dir}/plexspaces.db" "${db_dir}/plexspaces.db-wal" "${db_dir}/plexspaces.db-shm" 2>/dev/null || true
  rm -f "${db_dir}/plexspaces-${HTTP_PORT}.db" "${db_dir}/plexspaces-${HTTP_PORT}.db-wal" "${db_dir}/plexspaces-${HTTP_PORT}.db-shm" 2>/dev/null || true
  rm -f /tmp/app_*.zip 2>/dev/null || true
  echo "  Done."
}

start_embedded_actor() {
  local server_log="${1:-/dev/null}"
  local PERF_ACTOR_BIN="$REPO_ROOT/target/release/perf_actor"
  local PERF_ACTOR_SRC="$LOAD_TEST_DIR/apps/rust/embedded/perf_actor"
  lsof -ti:"$EMBEDDED_PORT" 2>/dev/null | xargs kill -9 2>/dev/null || true
  sleep 0.3
  # Always built: cargo skips an up-to-date build, and a stale binary would measure old code.
  echo "Building embedded actor (release)..."
  CARGO_TARGET_DIR="$REPO_ROOT/target" \
    cargo build --release --manifest-path "$PERF_ACTOR_SRC/Cargo.toml"
  local HEARTBEAT_INTERVAL_MS="${PLEXSPACES_HEARTBEAT_INTERVAL_MS:-15000}"
  # PERF_MAX_VIRTUAL_POOL: cap for LRU eviction of virtual actors. 0 = unlimited.
  # Default 0 (unlimited) so lifecycle and throughput tests never hit an artificial cap.
  # Capacity tests pass explicit values via _restart_embedded_server_with_pool().
  local MAX_VIRTUAL_POOL="${PERF_MAX_VIRTUAL_POOL-0}"
  echo "Starting embedded actor on port $EMBEDDED_PORT (warm_count=$WARM_COUNT  max_virtual_pool=$MAX_VIRTUAL_POOL) → $server_log"
  if [ "$NO_AUTH" -eq 1 ]; then
    RUST_LOG=info PERF_WARM_COUNT="$WARM_COUNT" PLEXSPACES_DISABLE_AUTH=1 \
      PLEXSPACES_HEARTBEAT_INTERVAL_MS="$HEARTBEAT_INTERVAL_MS" \
      PERF_MAX_VIRTUAL_POOL="$MAX_VIRTUAL_POOL" \
      "$PERF_ACTOR_BIN" "$EMBEDDED_PORT" >> "$server_log" 2>&1 &
  else
    RUST_LOG=info PERF_WARM_COUNT="$WARM_COUNT" \
      PLEXSPACES_HEARTBEAT_INTERVAL_MS="$HEARTBEAT_INTERVAL_MS" \
      PERF_MAX_VIRTUAL_POOL="$MAX_VIRTUAL_POOL" \
      "$PERF_ACTOR_BIN" "$EMBEDDED_PORT" >> "$server_log" 2>&1 &
  fi
  MANAGED_SERVER_PID=$!
  _wait_for_http "http://localhost:$EMBEDDED_PORT/api/v1/dashboard/summary" "Embedded actor" "$MANAGED_SERVER_PID"
}

start_wasm_server() {
  local server_log="${1:-/dev/null}"
  local PLEXSPACES_BIN="$REPO_ROOT/target/release/plexspaces"
  lsof -ti:"$HTTP_PORT" 2>/dev/null | xargs kill -9 2>/dev/null || true
  sleep 0.3
  if [ ! -f "$PLEXSPACES_BIN" ]; then
    echo "Building plexspaces (release)..."
    cargo build --release -p plexspaces-cli
  fi
  local HEARTBEAT_INTERVAL_MS="${PLEXSPACES_HEARTBEAT_INTERVAL_MS:-15000}"
  echo "Starting main WASM server (release) on port $HTTP_PORT → $server_log"
  # Log level: warn globally + debug for actor/WASM/application layers so errors are
  # visible in server.log without the volume of info-level journal/sqlite chatter.
  # Matches scripts/server.sh pattern.
  local _rust_log="warn,plexspaces_actor=debug,plexspaces_node=debug,plexspaces_services=debug,plexspaces_wasm_runtime=debug,plexspaces_application=debug"
  if [ "$NO_AUTH" -eq 1 ]; then
    env -u PLEXSPACES_JWT_SECRET -u COMMON_AUTH_JWT_SECRET \
        RUST_LOG="$_rust_log" \
        RUST_BACKTRACE=1 \
        WASMTIME_BACKTRACE_DETAILS=1 \
        PLEXSPACES_SAVE_WASM_APPS=1 \
        PLEXSPACES_JWT_PRIVATE_KEY_FILE="${PLEXSPACES_JWT_PRIVATE_KEY_FILE:-$REPO_ROOT/certs/jwt-es256.pem}" \
        PLEXSPACES_DISABLE_AUTH=1 \
        PLEXSPACES_HEARTBEAT_INTERVAL_MS="$HEARTBEAT_INTERVAL_MS" \
      "$PLEXSPACES_BIN" start \
        --node-id "load-test-node-${HTTP_PORT}" \
        --listen-addr "0.0.0.0:${HTTP_PORT}" \
        --release-config "$REPO_ROOT/release.yaml" >> "$server_log" 2>&1 &
  else
    env -u PLEXSPACES_JWT_SECRET -u COMMON_AUTH_JWT_SECRET \
        RUST_LOG="$_rust_log" \
        RUST_BACKTRACE=1 \
        WASMTIME_BACKTRACE_DETAILS=1 \
        PLEXSPACES_SAVE_WASM_APPS=1 \
        PLEXSPACES_JWT_PRIVATE_KEY_FILE="${PLEXSPACES_JWT_PRIVATE_KEY_FILE:-$REPO_ROOT/certs/jwt-es256.pem}" \
        PLEXSPACES_DISABLE_AUTH=0 \
        PLEXSPACES_HEARTBEAT_INTERVAL_MS="$HEARTBEAT_INTERVAL_MS" \
      "$PLEXSPACES_BIN" start \
        --node-id "load-test-node-${HTTP_PORT}" \
        --listen-addr "0.0.0.0:${HTTP_PORT}" \
        --release-config "$REPO_ROOT/release-auth.yaml" >> "$server_log" 2>&1 &
  fi
  MANAGED_MAIN_PID=$!
  _wait_for_http "http://localhost:$HTTP_PORT/api/v1/dashboard/summary" "Main WASM server" "$MANAGED_MAIN_PID"
}

# Deploy and wait for ready for a single WASM language.
deploy_wasm_lang() {
  local lang_item="$1"
  local APP_DIR WASM
  case "$lang_item" in
    python)
      APP_DIR="$LOAD_TEST_DIR/apps/python/apps/perf_actor"
      WASM="$APP_DIR/perf_actor.wasm"
      ;;
    go)
      APP_DIR="$LOAD_TEST_DIR/apps/go/apps/perf_actor"
      WASM="$REPO_ROOT/target/load-test/go/perf_actor/perf_actor.wasm"
      ;;
    typescript)
      APP_DIR="$LOAD_TEST_DIR/apps/typescript/apps/perf_actor"
      WASM="$REPO_ROOT/target/load-test/typescript/perf_actor/perf_actor.wasm"
      ;;
    rust-wasm)
      APP_DIR="$LOAD_TEST_DIR/apps/rust/apps/perf_actor"
      WASM="$REPO_ROOT/target/load-test/rust/perf_actor/perf_actor.wasm"
      ;;
    *) echo "  ERROR: unknown WASM lang $lang_item"; return 1 ;;
  esac
  if [ ! -f "$APP_DIR/build.sh" ]; then
    echo "  ERROR: build.sh not found: $APP_DIR/build.sh"; return 1
  fi
  if ! (bash "$APP_DIR/build.sh" 2>&1); then
    echo "  ERROR: $lang_item build failed"; return 1
  fi
  if [ ! -f "$WASM" ]; then
    echo "  ERROR: $lang_item build ok but $WASM not found"; return 1
  fi
  deploy_app "$APP_DIR" "perf-$lang_item" "$WASM" || return 1
  # Wait for app to reach running status
  local _deadline=$((SECONDS + 60))
  local _app_id="perf-${lang_item}"
  echo "  Waiting for $lang_item app to become ready..."
  while [ $SECONDS -lt $_deadline ]; do
    local _apps_json
    _apps_json=$(curl -s -H "x-tenant-id: default" \
      "$BASE_URL/api/v1/dashboard/applications" 2>/dev/null || true)
    local _status
    _status=$(echo "$_apps_json" | python3 -c "
import json, sys
try:
  data = json.load(sys.stdin)
  apps = data.get('applications', [])
  for a in apps:
    if a.get('name') == '$_app_id' and a.get('status', 0) == 3:
      print(3); sys.exit(0)
  print(0)
except Exception:
  print(0)
" 2>/dev/null || echo "0")
    if [ "$_status" = "3" ]; then
      echo "  ✓ $lang_item app ready"
      return 0
    fi
    sleep 1
  done
  echo "  WARNING: $lang_item app not ready after 60s — proceeding"
}

# Run tests for one language with a fully isolated server lifecycle (clean → start → deploy → k6 → stop).
# When START_SERVER=0, just runs k6 (existing behaviour).
# Current language dir (set inside run_lang_isolated, used by run_k6 and collect.sh).
CURRENT_LANG_DIR=""
FAILED_RUNS=()           # labels of k6 runs that exited non-zero (reported at the end)
CURRENT_LANG_MONITOR_PID=""

stop_lang_monitor() {
  if [ -n "$CURRENT_LANG_MONITOR_PID" ]; then
    kill "$CURRENT_LANG_MONITOR_PID" 2>/dev/null || true
    CURRENT_LANG_MONITOR_PID=""
  fi
}

run_lang_isolated() {
  local lang="$1"; shift
  local run_fn="$1"; shift

  # Per-language output directory — all logs, metrics, snapshots land here.
  CURRENT_LANG_DIR="$REPORT_DIR/lang-${lang}"
  mkdir -p "$CURRENT_LANG_DIR"

  if [ "$START_SERVER" -ne 1 ]; then
    "$run_fn" "$lang" "$@"
    return
  fi

  echo ""
  echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
  echo "  Isolated run: $lang"
  echo "  Output dir:   $CURRENT_LANG_DIR"
  echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"

  # Stop any previous managed servers and monitors from the prior language
  stop_lang_monitor
  stop_managed_server
  stop_managed_main_server

  _clean_plexspaces_state

  # Start server and capture its stdout+stderr to a log in the lang dir.
  local server_log="$CURRENT_LANG_DIR/server.log"
  if [ "$lang" = "rust-embedded" ]; then
    start_embedded_actor "$server_log"
  else
    start_wasm_server "$server_log"
    deploy_wasm_lang "$lang" || {
      echo "  ERROR: deploy failed for $lang — skipping test"
      stop_managed_main_server
      return 1
    }
  fi

  # Start per-language monitoring (CSV + snapshots in lang dir).
  local lang_csv="$CURRENT_LANG_DIR/metrics.csv"
  local lang_kill_file="$CURRENT_LANG_DIR/.oom_kill"
  if [ -f "$LOAD_TEST_DIR/monitoring/collect.sh" ]; then
    bash "$LOAD_TEST_DIR/monitoring/collect.sh" \
      "$EMBEDDED_URL" "$BASE_URL" "$lang_csv" \
      5 "$MEM_LIMIT_MB" "$lang_kill_file" &
    CURRENT_LANG_MONITOR_PID=$!
    echo "  Lang monitor started (PID $CURRENT_LANG_MONITOR_PID) → $lang_csv"
  fi

  "$run_fn" "$lang" "$@"
  local _exit=$?

  stop_lang_monitor

  if [ "$lang" = "rust-embedded" ]; then
    stop_managed_server
  else
    stop_managed_main_server
    sleep 3
  fi
  return $_exit
}

# Check if the managed server for the given lang is still alive; restart if not.
# For WASM langs this also re-deploys the app since a fresh server loses it.
_ensure_server_alive() {
  local lang="$1"
  [ "$START_SERVER" -ne 1 ] && return
  local _check_url
  if [ "$lang" = "rust-embedded" ]; then
    _check_url="$EMBEDDED_URL/api/v1/dashboard/summary"
  else
    _check_url="$BASE_URL/api/v1/dashboard/summary"
  fi
  if curl -sf -o /dev/null "$_check_url" -H "x-tenant-id: default" \
       ${PLEXSPACES_TEST_TOKEN:+-H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN"} 2>/dev/null; then
    return 0  # still alive
  fi
  echo "  WARNING: server not responding at $_check_url — restarting for $lang"
  local server_log="${CURRENT_LANG_DIR:-$REPORT_DIR}/server.log"
  stop_lang_monitor
  if [ "$lang" = "rust-embedded" ]; then
    stop_managed_server
    start_embedded_actor "$server_log"
  else
    stop_managed_main_server
    start_wasm_server "$server_log"
    deploy_wasm_lang "$lang" || echo "  WARNING: redeploy failed for $lang after restart"
  fi
  # Resume monitoring
  local lang_csv="${CURRENT_LANG_DIR:-$REPORT_DIR}/metrics.csv"
  local lang_kill_file="${CURRENT_LANG_DIR:-$REPORT_DIR}/.oom_kill"
  if [ -f "$LOAD_TEST_DIR/monitoring/collect.sh" ]; then
    bash "$LOAD_TEST_DIR/monitoring/collect.sh" \
      "$EMBEDDED_URL" "$BASE_URL" "$lang_csv" \
      5 "$MEM_LIMIT_MB" "$lang_kill_file" &
    CURRENT_LANG_MONITOR_PID=$!
  fi
}

# Restart the embedded actor server with a specific PERF_MAX_VIRTUAL_POOL value.
# No-op when START_SERVER=0 (externally managed server — caller must set the env themselves).
# Appends to the existing server.log so the full run history is preserved.
_restart_embedded_server_with_pool() {
  local pool="$1"
  [ "$START_SERVER" -ne 1 ] && return
  [ -z "$CURRENT_LANG_DIR" ] && return
  echo ""
  echo "  ── Restarting embedded server with PERF_MAX_VIRTUAL_POOL=${pool} ──"
  stop_lang_monitor
  stop_managed_server
  local server_log="$CURRENT_LANG_DIR/server.log"
  PERF_MAX_VIRTUAL_POOL="$pool" start_embedded_actor "$server_log"
  # Resume monitoring after restart
  local lang_csv="$CURRENT_LANG_DIR/metrics.csv"
  local lang_kill_file="$CURRENT_LANG_DIR/.oom_kill"
  if [ -f "$LOAD_TEST_DIR/monitoring/collect.sh" ]; then
    bash "$LOAD_TEST_DIR/monitoring/collect.sh" \
      "$EMBEDDED_URL" "$BASE_URL" "$lang_csv" \
      5 "$MEM_LIMIT_MB" "$lang_kill_file" &
    CURRENT_LANG_MONITOR_PID=$!
  fi
}

_wait_for_http() {
  local url="$1" name="$2" pid="$3"
  for _i in $(seq 1 30); do
    sleep 0.5
    if curl -sf -o /dev/null "$url" -H "x-tenant-id: default" 2>/dev/null; then
      echo "  $name ready (PID $pid)"
      return 0
    fi
  done
  echo "  WARNING: $name did not become ready within 15s"
}

if [ "$START_SERVER" -eq 1 ]; then
  # Per-language isolation: each language gets its own clean start inside the mode loops.
  # Build binaries now (once) so the per-lang cycle only starts/stops, not rebuilds.
  PERF_ACTOR_BIN="$REPO_ROOT/target/release/perf_actor"
  PERF_ACTOR_SRC="$LOAD_TEST_DIR/apps/rust/embedded/perf_actor"
  PLEXSPACES_BIN="$REPO_ROOT/target/release/plexspaces"

  _needs_embedded_build=0
  _needs_wasm_build=0
  [ "$MODE" != bench ] && echo "$RUN_LANGS" | grep -qw "rust-embedded" && _needs_embedded_build=1
  for _rl in $RUN_LANGS; do [ "$_rl" != "rust-embedded" ] && _needs_wasm_build=1; done

  if [ "$_needs_embedded_build" -eq 1 ]; then
    echo "Building embedded actor (release)..."
    CARGO_TARGET_DIR="$REPO_ROOT/target" \
      cargo build --release --manifest-path "$PERF_ACTOR_SRC/Cargo.toml"
  fi
  if [ "$_needs_wasm_build" -eq 1 ] && [ ! -f "$PLEXSPACES_BIN" ]; then
    echo "Building plexspaces (release)..."
    cargo build --release -p plexspaces-cli
  fi

  trap 'stop_load_generators;
        declare -f stop_lang_monitor         >/dev/null 2>&1 && stop_lang_monitor;
        declare -f stop_monitoring             >/dev/null 2>&1 && stop_monitoring;
        declare -f stop_profiling              >/dev/null 2>&1 && stop_profiling;
        declare -f stop_managed_server         >/dev/null 2>&1 && stop_managed_server;
        declare -f stop_managed_main_server    >/dev/null 2>&1 && stop_managed_main_server' EXIT INT TERM
else
  trap 'stop_load_generators;
        declare -f stop_lang_monitor >/dev/null 2>&1 && stop_lang_monitor;
        declare -f stop_monitoring   >/dev/null 2>&1 && stop_monitoring' EXIT INT TERM
fi

# macOS ephemeral port exhaustion is prevented by using a per-VU _connected flag
# in each k6 scenario (one TCP connection per VU, no reconnect per iteration).
# No sudo/sysctl needed.

# ─── Check prerequisites ─────────────────────────────────────────────────────
if ! command -v k6 >/dev/null 2>&1; then
  echo "ERROR: k6 not found. Install with: brew install k6"
  exit 1
fi

# Node.js runs the websocket, actor-capacity and spawn scenarios.
if [[ "$MODE" == "ws-connections" || "$MODE" == "ws-capacity" || "$MODE" == "actor-capacity" || "$MODE" == "spawn" ]]; then
  if ! command -v node >/dev/null 2>&1; then
    echo "ERROR: node not found. Install Node.js 18+ to run capacity scripts."
    exit 1
  fi
  # Install npm deps if not present (ws package).
  if [ ! -d "$SCRIPTS_DIR/node_modules" ]; then
    echo "Installing Node.js dependencies (npm install in load-test/scripts/)..."
    npm --prefix "$SCRIPTS_DIR" install --quiet
  fi
fi

# Compute whether we need a WASM server (used by deploy check below).
_needs_wasm_check=0
for _rl in $RUN_LANGS; do [ "$_rl" != "rust-embedded" ] && _needs_wasm_check=1; done

# When START_SERVER=1, servers start per-language inside run_lang_isolated — skip pre-flight checks.
# The in-process benchmark (kind bench) uses no server and no auth.
if [ "$START_SERVER" -ne 1 ] && [ "$MODE" != "bench" ]; then
  # Check embedded actor (always required for rust-embedded tests)
  _needs_embedded_check=0
  echo "$RUN_LANGS" | grep -qw "rust-embedded" && _needs_embedded_check=1
  if [ "$_needs_embedded_check" -eq 1 ]; then
    if ! curl -sf -o /dev/null "$EMBEDDED_URL/api/v1/dashboard/summary" \
         -H "x-tenant-id: default" 2>/dev/null; then
      echo "WARNING: Embedded actor not responding at $EMBEDDED_URL"
      echo "  Start it with:"
      echo "    PERF_WARM_COUNT=10 RUST_LOG=warn target/release/perf_actor $EMBEDDED_PORT &"
    fi
  fi

  # Check main server (needed for any language other than pure rust-embedded)
  if [ "$_needs_wasm_check" -eq 1 ]; then
    if ! curl -sf -o /dev/null -w "%{http_code}" "$BASE_URL/" 2>/dev/null | grep -q "^[23]"; then
      echo "WARNING: Main server not responding at $BASE_URL"
    fi
  fi
fi

# JWT token — auth is ON by default; use --no-auth only when server runs with PLEXSPACES_DISABLE_AUTH=1
if [ "$NO_AUTH" -eq 0 ] && [ "$MODE" != "bench" ]; then
  if [ -z "${PLEXSPACES_TEST_TOKEN:-}" ] && [ -f "$REPO_ROOT/scripts/gen-test-jwt.sh" ]; then
    source ~/venv/bin/activate 2>/dev/null || true
    JWT_OUTPUT="$(PLEXSPACES_JWT_PRIVATE_KEY_FILE="$REPO_ROOT/certs/jwt-es256.pem" \
      "$REPO_ROOT/scripts/gen-test-jwt.sh" 2>/dev/null)" || true
    eval "$JWT_OUTPUT" 2>/dev/null || true
  fi
  # When START_SERVER=1, servers start per-language — skip live verification here.
  if [ "$START_SERVER" -ne 1 ] && [ -n "${PLEXSPACES_TEST_TOKEN:-}" ]; then
    CHECK_URL="$EMBEDDED_URL/api/v1/dashboard/summary"
    HTTP_CODE=$(curl -sf -o /dev/null -w "%{http_code}" "$CHECK_URL" \
      -H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN" 2>/dev/null || echo "000")
    if [[ "$HTTP_CODE" != "200" && "$HTTP_CODE" != "204" ]]; then
      echo "ERROR: JWT auth verification failed (HTTP $HTTP_CODE)."
      echo "  Re-run with PLEXSPACES_TEST_TOKEN='' to regenerate, or use --no-auth"
      exit 1
    fi
    echo "  Auth: JWT verified OK (HTTP $HTTP_CODE)"
  elif [ -z "${PLEXSPACES_TEST_TOKEN:-}" ]; then
    echo "WARNING: No JWT token available. Requests will be sent without auth."
  fi
fi

# ─── Build common k6 env args ────────────────────────────────────────────────
COMMON_ARGS=(
  -e "BASE_URL=$BASE_URL"
  -e "EMBEDDED_URL=$EMBEDDED_URL"
  -e "WARM_COUNT=$WARM_COUNT"
)
[ "$NO_AUTH" -eq 1 ] && COMMON_ARGS+=(-e "PLEXSPACES_NO_AUTH=1")
[ "$NO_AUTH" -eq 0 ] && [ -n "${PLEXSPACES_TEST_TOKEN:-}" ] && COMMON_ARGS+=(-e "PLEXSPACES_TEST_TOKEN=$PLEXSPACES_TEST_TOKEN")
COMMON_ARGS+=(-e "MAX_WASM_INSTANCES=$MAX_WASM_INSTANCES")

# ─── Monitoring + memory watchdog ────────────────────────────────────────────
MONITOR_PID=""
KILL_FILE="$REPORT_DIR/.oom_kill"

start_monitoring() {
  if [ -f "$LOAD_TEST_DIR/monitoring/collect.sh" ]; then
    bash "$LOAD_TEST_DIR/monitoring/collect.sh" \
      "$EMBEDDED_URL" "$BASE_URL" "$REPORT_DIR/metrics.csv" \
      5 "$MEM_LIMIT_MB" "$KILL_FILE" &
    MONITOR_PID=$!
    echo "  Monitoring started (PID $MONITOR_PID, mem limit ${MEM_LIMIT_MB}MB) → $REPORT_DIR/metrics.csv"
  fi
}
stop_monitoring() {
  if [ -n "$MONITOR_PID" ]; then
    kill "$MONITOR_PID" 2>/dev/null || true
    MONITOR_PID=""
  fi
}

# Check if watchdog fired; call before starting a new scenario.
check_oom() {
  # The per-language monitor writes its reason into the language directory, the run-wide one into
  # the run directory.
  local kill_file="$KILL_FILE"
  [ -f "$kill_file" ] || kill_file="${CURRENT_LANG_DIR:-$REPORT_DIR}/.oom_kill"
  if [ -f "$kill_file" ]; then
    echo ""
    echo "╔═══════════════════════════════════════════════════════════════╗"
    echo "║  ⚠ MEMORY WATCHDOG FIRED — load test aborted                 ║"
    printf "║  Reason: %-53s║\n" "$(cat "$kill_file")"
    echo "╠═══════════════════════════════════════════════════════════════╣"
    printf "║  Report saved: %-47s║\n" "$REPORT_DIR"
    echo "╚═══════════════════════════════════════════════════════════════╝"
    stop_monitoring
    stop_profiling
    exit 2
  fi
}

# ─── Flamegraph ──────────────────────────────────────────────────────────────
# --profile: capture a CPU flamegraph every PROFILE_INTERVAL seconds for the
# lifetime of the test run.  Each capture is a 30s sample saved to the report
# dir as cpu-profile-<pid>-<seq>.json (samply) or cpu-sample-<pid>-<seq>.txt
# (macOS built-in 'sample').  The loop runs in the background and exits when
# stop_profiling() is called (via the PROFILE_STOP_FILE sentinel).
PROFILE_INTERVAL=${PROFILE_INTERVAL:-30}   # seconds between consecutive captures; set by --profile-interval
PROFILE_STOP_FILE=""      # set in start_profiling; checked by the loop

start_profiling() {
  if [ "$PROFILE" -eq 1 ] && [ -f "$LOAD_TEST_DIR/profiling/capture.sh" ]; then
    PROFILE_STOP_FILE="$REPORT_DIR/.profile_stop"
    echo "  Flamegraph: capturing every ${PROFILE_INTERVAL}s (stop file: $PROFILE_STOP_FILE)"
    (
      seq=0
      # Wait for a server process to appear before starting
      for _ in $(seq 1 12); do
        pgrep -f "perf_actor [0-9]" >/dev/null 2>&1 && break
        pgrep -f "plexspaces start" >/dev/null 2>&1 && break
        sleep 5
      done
      while [ ! -f "$PROFILE_STOP_FILE" ] && [ "$seq" -lt "$PROFILE_MAX_CAPTURES" ]; do
        seq=$(( seq + 1 ))
        CAPTURE_DIR="$REPORT_DIR/flamegraph-${seq}"
        mkdir -p "$CAPTURE_DIR"
        bash "$LOAD_TEST_DIR/profiling/capture.sh" "$CAPTURE_DIR" 30 2>/dev/null &
        # Wait for the next interval (or stop signal)
        end=$(( $(date +%s) + PROFILE_INTERVAL ))
        while [ "$(date +%s)" -lt "$end" ] && [ ! -f "$PROFILE_STOP_FILE" ]; do
          sleep 2
        done
      done
    ) &
  fi
}

stop_profiling() {
  if [ -n "$PROFILE_STOP_FILE" ]; then
    touch "$PROFILE_STOP_FILE"
  fi
}

# ─── Pre-warm WASM actors from bash before k6 starts ────────────────────────
# Sends warmup requests directly (not via k6) so the WASM module is guaranteed
# to be in the kernel page cache when k6 VUs start. This matters when multiple
# languages run back-to-back: previous tests can evict the next lang's WASM pages.
prewarm_wasm() {
  local app_id="$1" pool="$2" rounds="${3:-5}"
  [[ "$NO_AUTH" -eq 1 ]] || return 0  # Only needed in no-auth test mode
  local auth_hdr=""
  [ -n "${PLEXSPACES_TEST_TOKEN:-}" ] && auth_hdr="-H 'Authorization: Bearer $PLEXSPACES_TEST_TOKEN'"
  echo "  Pre-warming $app_id (pool=$pool, rounds=$rounds)..."
  for i in $(seq 1 "$pool"); do
    for r in $(seq 1 "$rounds"); do
      curl -sf -o /dev/null -X POST \
        "$BASE_URL/api/v1/actors/$app_id/kv-vu${i}:PerfActor/ask?timeout=35" \
        -H "x-tenant-id: default" \
        ${PLEXSPACES_TEST_TOKEN:+-H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN"} \
        -H "Content-Type: application/json" \
        -d "{\"op\":\"kv_put\",\"key\":\"_prewarm_${i}_${r}\",\"value\":\"w\"}" 2>/dev/null || \
        echo "    [warn] prewarm $app_id kv-vu${i} round $r failed"
    done
  done
  echo "  Pre-warm done."
}

# ─── Snapshot helpers ────────────────────────────────────────────────────────

# Convert a duration string (30s, 2m, 5m, 1h) to integer seconds.
duration_to_seconds() {
  local d="$1"
  case "$d" in
    *h) echo $(( ${d%h} * 3600 )) ;;
    *m) echo $(( ${d%m} * 60 )) ;;
    *s) echo "${d%s}" ;;
    *)  echo "$d" ;;   # already numeric
  esac
}

# Take a single Prometheus / metrics-table snapshot into the lang snapshots dir.
# Called from a background subshell inside run_k6 after sleeping to midpoint.
take_snap() {
  local snap_dir="$1"
  local label="$2"
  mkdir -p "$snap_dir"
  local TS; TS="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  local snap_file="$snap_dir/snap_${label}_${TS//:/-}.json"

  local EMB_JSON MAIN_JSON EMB_ACTORS MAIN_ACTORS EMB_RSS MAIN_RSS
  EMB_JSON="$(curl -sf -H "x-tenant-id: default" "$EMBEDDED_URL/api/v1/dashboard/summary" 2>/dev/null || echo '{}')"
  MAIN_JSON="$(curl -sf -H "x-tenant-id: default" "$BASE_URL/api/v1/dashboard/summary" 2>/dev/null || echo '{}')"
  EMB_ACTORS=$(echo "$EMB_JSON"  | jq '[.actors_by_type // {} | to_entries[].value] | add // 0' 2>/dev/null || echo 0)
  MAIN_ACTORS=$(echo "$MAIN_JSON" | jq '[.actors_by_type // {} | to_entries[].value] | add // 0' 2>/dev/null || echo 0)

  local EMB_PID MAIN_PID EMB_RSS_MB MAIN_RSS_MB
  EMB_PID=$(pgrep -f "perf_actor [0-9]" 2>/dev/null | head -1 || true)
  MAIN_PID=$(pgrep -f "plexspaces start" 2>/dev/null | head -1 || true)
  EMB_RSS_MB=$(ps -o rss= -p "$EMB_PID" 2>/dev/null | awk '{printf "%.1f", $1/1024}' || echo "0")
  MAIN_RSS_MB=$(ps -o rss= -p "$MAIN_PID" 2>/dev/null | awk '{printf "%.1f", $1/1024}' || echo "0")

  {
    echo "{"
    echo "  \"timestamp\": \"$TS\","
    echo "  \"main_actors\": $MAIN_ACTORS,"
    echo "  \"main_rss_mb\": $MAIN_RSS_MB,"
    echo "  \"embedded_actors\": $EMB_ACTORS,"
    echo "  \"embedded_rss_mb\": $EMB_RSS_MB,"
    printf '  "main_metrics_table": '
    curl -sf -H "x-tenant-id: default" "$BASE_URL/api/v1/dashboard/metrics-table" 2>/dev/null || echo "null"
    echo ","
    printf '  "embedded_metrics_table": '
    curl -sf -H "x-tenant-id: default" "$EMBEDDED_URL/api/v1/dashboard/metrics-table" 2>/dev/null || echo "null"
    echo ","
    printf '  "main_summary": '
    curl -sf -H "x-tenant-id: default" "$BASE_URL/api/v1/dashboard/summary" 2>/dev/null || echo "null"
    echo ""
    echo "}"
  } > "$snap_file" 2>/dev/null || true
}

# ─── Run a single k6 scenario ────────────────────────────────────────────────
# Logs go to CURRENT_LANG_DIR if set (per-lang isolation), else REPORT_DIR.
run_k6() {
  check_oom   # bail immediately if watchdog already fired

  local scenario="$1"; shift
  local label="$1"; shift
  local extra_args=("$@")
  local out_dir="${CURRENT_LANG_DIR:-$REPORT_DIR}"
  local log_file="$out_dir/${label}.log"

  local start_ts; start_ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  local start_epoch; start_epoch="$(date +%s)"
  echo ""
  echo "─── $label ────────────────────────────────────────────────────"
  echo "  Start: $start_ts"

  # Pre-flight: confirm the target server is reachable. Skip the scenario if not.
  # Determine which URL to check based on the extra args passed to k6.
  local _check_url="$BASE_URL/api/v1/dashboard/summary"
  local _ea
  for _ea in "${extra_args[@]}"; do
    [[ "$_ea" == "LANG=rust-embedded" || "$_ea" == *"embedded"* ]] && _check_url="$EMBEDDED_URL/api/v1/dashboard/summary"
  done
  if ! curl -sf -o /dev/null "$_check_url" -H "x-tenant-id: default" \
       ${PLEXSPACES_TEST_TOKEN:+-H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN"} 2>/dev/null; then
    echo "  SKIP: server not reachable at $_check_url — skipping $label"
    return 0
  fi

  # Schedule one snapshot at ~55% through the test duration (just past midpoint).
  local snap_dir="${CURRENT_LANG_DIR:-$REPORT_DIR}/snapshots"
  local dur_secs; dur_secs="$(duration_to_seconds "$DURATION")"
  local snap_delay=$(( dur_secs * 55 / 100 ))
  ( sleep "$snap_delay"; take_snap "$snap_dir" "$label" ) &
  local snap_pid=$!

  local k6_exit_file; k6_exit_file="$(mktemp)"
  { k6 run "${COMMON_ARGS[@]}" "${extra_args[@]}" -e "STARTED_AT_EPOCH_S=$start_epoch" \
      "$SCENARIOS_DIR/${scenario}.js" 2>&1; echo "$?" > "$k6_exit_file"; } | \
    tee "$log_file" | \
    grep -v "^running (" | \
    grep -v -E "^\w.*\[  *[0-9]+%.*\] [0-9]+ VUs" | \
    grep -v "reflect.methodValueCall (native)" | \
    grep -v "at default (file://" | \
    grep -v "^$" || true
  local k6_exit; k6_exit="$(cat "$k6_exit_file")"; rm -f "$k6_exit_file"
  # A timed run took its snapshot at 55% of the duration, long before k6 ended. An iteration-bound
  # run can end before that, so cancel the pending timer instead of waiting for it.
  pkill -P "$snap_pid" 2>/dev/null || true
  wait "$snap_pid" 2>/dev/null || true
  local end_ts; end_ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  local elapsed_s=$(( $(date +%s) - start_epoch ))
  echo "  Saved: $log_file"
  echo "  End: $end_ts  (${elapsed_s}s)"
  # Cooldown: skip for capacity tests (they run their own timing and have no immediate successor).
  # For regular scenarios, wait 7s for in-flight actor replies to expire (actor ask timeout = 5s).
  case "$scenario" in
    actor_capacity|ws_connections) ;;
    *) sleep 7 ;;
  esac
  check_oom   # the watchdog stopped this run: abort with its reason
  if [[ "$k6_exit" -ne 0 ]]; then
    echo ""
    echo "╔══════════════════════════════════════════════════════════════╗" >&2
    echo "║  SCENARIO FAILED: $label" >&2
    echo "╠══════════════════════════════════════════════════════════════╣" >&2
    echo "║  Exit code: $k6_exit   Full log: $log_file" >&2
    echo "╠══════════════════════════════════════════════════════════════╣" >&2
    grep -iE "ERRO|level=error|threshold.*crossed|GoError" "$log_file" \
      | grep -v "reflect.methodValueCall" | grep -v "at default (file://" \
      | sort -u | head -10 | sed 's/^/║  /' >&2
    echo "╚══════════════════════════════════════════════════════════════╝" >&2
    # A crossed threshold or a failed run must not stop the sweep: the remaining runs and the
    # report are still wanted. The script exits non-zero at the end.
    FAILED_RUNS+=("$label")
  fi
}

# ─── Deploy WASM actors (skip for rust-embedded) ─────────────────────────────
deploy_app() {
  local app_dir="$1" app_id="$2" wasm_file="$3"
  local config_file="$app_dir/app-config.toml"
  if [ ! -f "$wasm_file" ]; then
    echo "  ERROR: $app_id: WASM not found: $wasm_file"
    return 1
  fi
  if [ ! -f "$config_file" ]; then
    echo "  ERROR: $app_id: app-config.toml not found: $config_file"
    return 1
  fi
  echo "  Deploying $app_id..."
  # zip appends .zip when the destination has no extension, so name the file explicitly.
  local tmp_base; tmp_base="$(mktemp /tmp/app_XXXXXX)"
  local tmp_zip="${tmp_base}.zip"
  rm -f "$tmp_base"   # remove the 0-byte placeholder mktemp created
  if ! zip -j "$tmp_zip" "$wasm_file" "$config_file" >/dev/null 2>&1; then
    rm -f "$tmp_zip"
    echo "  ERROR: $app_id: zip failed"
    return 1
  fi
  local deploy_out http_code
  deploy_out=$(curl -s -w "\n%{http_code}" -X POST "$BASE_URL/api/v1/applications/deploy" \
    -H "x-tenant-id: default" \
    ${PLEXSPACES_TEST_TOKEN:+-H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN"} \
    -F "application_id=$app_id" -F "name=$app_id" -F "version=1.0.0" \
    -F "app_file=@$tmp_zip" 2>/dev/null) || deploy_out="error\n000"
  http_code=$(echo "$deploy_out" | tail -n1)
  rm -f "$tmp_zip"
  if [ "$http_code" = "200" ]; then
    echo "  ✓ $app_id"
  else
    local body; body=$(echo "$deploy_out" | sed '$d')
    echo "  ERROR: $app_id deploy HTTP $http_code: $body"
    return 1
  fi
}

# Batch deploy (only when START_SERVER=0 and server is pre-running externally).
# When START_SERVER=1, deploy is done per-language inside run_lang_isolated.
if [ "$START_SERVER" -eq 0 ] && [ "$NO_DEPLOY" -eq 0 ] && [ "$_needs_wasm_check" -eq 1 ]; then
  echo ""; echo "Deploying WASM actors (batch, server already running)..."
  DEPLOY_FAILED=0
  for lang_item in python go typescript rust-wasm; do
    echo "$RUN_LANGS" | grep -qw "$lang_item" || continue
    deploy_wasm_lang "$lang_item" || { DEPLOY_FAILED=1; break; }
  done
  if [ "$DEPLOY_FAILED" -eq 1 ]; then
    echo "ERROR: WASM build/deploy failed. Fix the errors above before running load tests."
    exit 1
  fi
fi

# ─── Start monitoring + profiling ────────────────────────────────────────────
# When START_SERVER=1, monitoring runs per-language inside run_lang_isolated.
# Start global monitoring only when using a pre-running external server.
{ [ "$START_SERVER" -ne 1 ] || [ "$MODE" = bench ]; } && start_monitoring
start_profiling

# ─── Which VUs list to run ───────────────────────────────────────────────────
# ─── Scenario dispatch ───────────────────────────────────────────────────────
# ─── Memory snapshot (for debugging wasmtime#8943 Store retention) ────────────
# Captures vmmap (macOS) or /proc/smaps_rollup (Linux) for the main WASM server.
# Saved to $REPORT_DIR/memsnap-<tag>.txt — open manually to see what's using memory.
capture_memory_snapshot() {
  local tag="${1:-unknown}"
  local main_pid
  main_pid=$(pgrep -f "plexspaces start" 2>/dev/null | head -1 || true)
  if [[ -z "$main_pid" ]]; then
    echo "  [memsnap] main server not running, skipping"
    return
  fi
  local snap="$REPORT_DIR/memsnap-${tag}.txt"
  echo "  [memsnap] capturing memory snapshot for PID $main_pid → $snap"
  if [[ "$(uname)" == "Darwin" ]]; then
    vmmap --wide "$main_pid" > "$snap" 2>&1 || true
  elif [[ -r "/proc/$main_pid/smaps" ]]; then
    cat "/proc/$main_pid/smaps" > "$snap" 2>&1 || true
  fi
  # Print top-10 regions by size
  if [[ -s "$snap" ]]; then
    echo "  [memsnap] top 10 regions by dirty size:"
    awk '/^[A-Za-z]/ { region=$0 }
         /Dirty:/ { gsub(" kB",""); gsub("Dirty:",""); dirty=$NF+0;
                    if (dirty>0) printf "  %8d kB  %s\n", dirty, region }' "$snap" \
      2>/dev/null | sort -rn | head -10 || true
  fi
}

# Wait for the main WASM server's RSS to drop below 1.5GB or for 60s max.
# WASM languages release their wasmtime Store heap during GC after the test ends.
wait_memory_recovery() {
  local limit_mb=1500
  local max_wait=60
  local elapsed=0
  local main_pid
  main_pid=$(pgrep -f "plexspaces start" 2>/dev/null | head -1 || true)
  [[ -z "$main_pid" ]] && return
  echo "  [recovery] waiting for server RSS to drop below ${limit_mb}MB (max ${max_wait}s)..."
  while [[ "$elapsed" -lt "$max_wait" ]]; do
    local rss_mb
    rss_mb=$(ps -o rss= -p "$main_pid" 2>/dev/null | awk '{printf "%d", $1/1024}' || echo "0")
    if [[ "$rss_mb" -lt "$limit_mb" ]]; then
      echo "  [recovery] RSS=${rss_mb}MB — OK, proceeding"
      return
    fi
    echo "  [recovery] RSS=${rss_mb}MB — waiting..."
    sleep 10
    elapsed=$((elapsed + 10))
  done
  # Capture a snapshot if we timed out — memory is still high, useful for debug
  local rss_mb
  rss_mb=$(ps -o rss= -p "$main_pid" 2>/dev/null | awk '{printf "%d", $1/1024}' || echo "0")
  echo "  [recovery] WARNING: RSS still ${rss_mb}MB after ${max_wait}s — capturing snapshot"
  capture_memory_snapshot "oom-wait-timeout"
}

# One k6 run per (actor kind, handler work size) of the scenario. Each leaves
# <label>.result.json (read by reports/report.py) next to its log.
run_echo() {
  local lang="$1"
  local out_dir="${CURRENT_LANG_DIR:-$REPORT_DIR}"
  local wasm_pool="$MAX_WASM_INSTANCES"
  [[ "$lang" != "rust-embedded" ]] && wasm_pool=1
  local kind work vus
  for kind in ${ACTOR_KINDS//,/ }; do
    # One unloaded run (a single client) per kind: its latency is the floor the report subtracts
    # to separate the cost of a request from the time spent queueing behind other requests.
    if [[ " ${VUS//,/ } " != *" 1 "* ]]; then
      local ulabel="echo_http_${lang}_${OP}_${kind}_unloaded"
      local uask=5
      [[ "$kind" == "virtual" ]] && uask=30
      test_type_banner "echo/http ($OP, actor=$kind, unloaded reference, 1 client)"
      DURATION=10s run_k6 "echo_http" "$ulabel" \
        -e "LANG=$lang" -e "VUS=1" -e "DURATION=10s" -e "ACTOR_TYPE=$kind" \
        -e "MAX_WASM_INSTANCES=$wasm_pool" -e "ASK_TIMEOUT=$uask" -e "OP=$OP" \
        -e "WORK=0" -e "CALIBRATION=1" -e "RESULT_FILE=$out_dir/${ulabel}.result.json"
    fi
    for work in ${WORK_LIST//,/ }; do
      for vus in ${VUS//,/ }; do
        local label="echo_http_${lang}_${OP}_${kind}"
        [[ "$WORK_LIST" == *,* ]] && label="${label}_work${work}"
        [[ "$VUS" == *,* ]] && label="${label}_vus${vus}"
        local ask_timeout=5
        [[ "$kind" == "virtual" ]] && ask_timeout=30
        test_type_banner "echo/http ($OP, actor=$kind, work=$work, vus=$vus)"
        run_k6 "echo_http" "$label" \
          -e "LANG=$lang" -e "VUS=$vus" -e "DURATION=$DURATION" -e "ACTOR_TYPE=$kind" \
          -e "MAX_WASM_INSTANCES=$wasm_pool" -e "ASK_TIMEOUT=$ask_timeout" -e "OP=$OP" \
          -e "WORK=$work" -e "RESULT_FILE=$out_dir/${label}.result.json"
      done
    done
  done
}

# Per-language start epoch stored in global vars (bash 3.2 compatible, no declare -A).
# Variable name: _LANG_EPOCH_<slug> — only [A-Za-z0-9_] allowed; all other chars replaced with _.
_lang_epoch_var() { echo "_LANG_EPOCH_$(echo "$1" | tr -cs 'A-Za-z0-9' '_')"; }

lang_banner_start() {
  local lang="$1"
  local ts; ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  local _var; _var="$(_lang_epoch_var "$lang")"
  printf -v "$_var" '%s' "$(date +%s)"
  echo ""
  echo "╔══════════════════════════════════════════════════════════════╗"
  printf "║  ▶ START  Language: %-43s║\n" "$lang"
  printf "║    Mode: %-12s  VUs: %-6s  Duration: %-14s║\n" "$MODE" "$VUS" "$DURATION"
  printf "║    Start: %-52s║\n" "$ts"
  echo "╚══════════════════════════════════════════════════════════════╝"
}

lang_banner_end() {
  local lang="$1"
  local ts; ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  local elapsed=""
  local _var; _var="$(_lang_epoch_var "$lang")"
  local _start="${!_var:-}"
  if [[ -n "$_start" ]]; then
    elapsed="  ($(( $(date +%s) - _start ))s)"
  fi
  echo ""
  echo "╔══════════════════════════════════════════════════════════════╗"
  printf "║  ✓ END    Language: %-43s║\n" "$lang"
  printf "║    End: %-54s║\n" "${ts}${elapsed}"
  echo "╚══════════════════════════════════════════════════════════════╝"
}

test_type_banner() {
  local test_type="$1"
  local ts; ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  echo ""
  echo "┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄"
  printf "  TEST TYPE: %s  [%s]\n" "$test_type" "$ts"
  echo "┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄┄"
}

# ─── Per-language k6 test functions (called by run_lang_isolated) ────────────

_kv_pool_for_lang() {
  local lang="$1"
  local pool="$MAX_WASM_INSTANCES"
  if [[ "$lang" == "go" || "$lang" == "typescript" ]]; then
    pool=2
  elif [[ "$lang" == "rust-wasm" || "$lang" == "python" ]]; then
    pool=1
  fi
  echo "$pool"
}

_run_kv_for_lang() {
  local lang="$1"
  local kv_pool
  kv_pool=$(_kv_pool_for_lang "$lang")
  if [[ "$lang" != "rust-embedded" ]]; then
    prewarm_wasm "perf-${lang}" "$kv_pool" 5
  fi
  test_type_banner "kv/http"
  run_k6 "kv_http" "kv_http_$lang" -e "LANG=$lang" -e "VUS=$VUS" -e "DURATION=$DURATION" -e "MAX_WASM_INSTANCES=$kv_pool"
}

_run_max_actors_for_lang() {
  local lang="$1"
  if [[ "$lang" == "rust-embedded" ]]; then
    # Embedded: full OOM ramp — spawn until memory limit, both eager and virtual.
    local run_modes=() _k
    for _k in ${ACTOR_KINDS//,/ }; do
      [[ "$_k" == "regular" ]] && run_modes+=("eager") || run_modes+=("$_k")
    done
    for _am in "${run_modes[@]}"; do
      test_type_banner "actor/capacity (lang=${lang} mode=${_am})"
      run_k6 "actor_capacity" "actor_capacity_${lang}_${_am}" \
        -e "LANG=${lang}" -e "ACTOR_MODE=${_am}" -e "MEMORY_LIMIT_MB=${MEM_LIMIT_MB}" \
        -e "MAX_DURATION=60m"
    done
  else
    # WASM: sanity check only — verify a small pool of actors can activate and respond.
    # Full OOM ramp is not run for WASM; use --mode actor-capacity (Node.js) for that.
    test_type_banner "actor/capacity (lang=${lang} — WASM sanity check, ${MAX_WASM_INSTANCES} actors)"
    run_k6 "actor_capacity" "actor_capacity_${lang}_sanity" \
      -e "LANG=${lang}" -e "ACTOR_MODE=eager" \
      -e "VUS=${MAX_WASM_INSTANCES}" -e "MAX_ACTORS=${MAX_WASM_INSTANCES}" \
      -e "MEMORY_LIMIT_MB=512" -e "MAX_DURATION=5m"
  fi
}

# ─── Node.js capacity script runner ─────────────────────────────────────────
# Runs one of the scripts in load-test/scripts/ with environment forwarded from
# the same flags used by run.sh (--mem-limit, --embedded-port, --lang, etc.).
# Logs are written to $CURRENT_LANG_DIR (set by run_lang_isolated) or $REPORT_DIR.
run_node_script() {
  local script_name="$1"   # actor_capacity.js | ws_capacity.js
  local label="$2"
  local extra_env=("${@:3}")   # KEY=VALUE pairs passed as env vars

  check_oom

  local out_dir="${CURRENT_LANG_DIR:-$REPORT_DIR}"
  local log_file="$out_dir/${label}.log"

  local start_ts; start_ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  local start_epoch; start_epoch="$(date +%s)"
  echo ""
  echo "─── $label (node) ──────────────────────────────────────────────"
  echo "  Start: $start_ts"

  # Build env: inherit EMBEDDED_URL / BASE_URL and no-auth settings, then add extras.
  # Note: callers may override BASE_URL via extra_env — keep EMBEDDED_URL as a separate key
  # but do NOT set BASE_URL here so callers can pass the correct value for their language.
  local node_env=(
    "EMBEDDED_URL=$EMBEDDED_URL"
    "MEMORY_LIMIT_MB=$MEM_LIMIT_MB"
    "CONCURRENCY=$NODE_CONCURRENCY"
  )
  [ "$NO_AUTH" -eq 1 ] && node_env+=("NO_AUTH=1")
  [ -n "${PLEXSPACES_TEST_TOKEN:-}" ] && node_env+=("AUTH_TOKEN=$PLEXSPACES_TEST_TOKEN")
  node_env+=("${extra_env[@]}")

  # Raise fd limit for ws_capacity (needs tens of thousands of open sockets).
  # Try 200000; fall back to 65536; ignore if already at max (non-root on macOS caps at kern.maxfilesperproc).
  (ulimit -n 200000 2>/dev/null || ulimit -n 65536 2>/dev/null || true
   env "${node_env[@]}" node "$SCRIPTS_DIR/$script_name") 2>&1 | tee "$log_file" || true
  local end_ts; end_ts="$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  local elapsed_s=$(( $(date +%s) - start_epoch ))
  echo "  Saved: $log_file"
  echo "  End: $end_ts  (${elapsed_s}s)"
}

_run_node_ws_capacity() {
  local lang="$1"
  test_type_banner "ws/capacity (node — ramp to memory limit)"
  run_node_script "ws_capacity.js" "ws_capacity_${lang}" \
    "WS_URL=$(echo "$EMBEDDED_URL" | sed 's|^http|ws|')/ws" \
    "BASE_URL=$EMBEDDED_URL" \
    "TARGET=500000" \
    "BATCH_SIZE=200" \
    "RAMP_INTERVAL_MS=300" \
    "HB_INTERVAL_MS=15000"
}

_run_node_actor_capacity() {
  local lang="$1"
  local target_url="$EMBEDDED_URL"
  [[ "$lang" != "rust-embedded" ]] && target_url="$BASE_URL"
  local cap="$NODE_CONCURRENCY"
  [[ "$lang" != "rust-embedded" ]] && cap="$MAX_WASM_INSTANCES"

  # The scenario's actor kinds (regular and/or virtual) are the modes to run.
  local run_modes=(${ACTOR_KINDS//,/ })

  for _am in "${run_modes[@]}"; do
    test_type_banner "actor/capacity (node — ${_am}, spawn to memory limit)"

    if [[ "$_am" == "virtual" ]]; then
      # Virtual mode: eager activation, accumulate virtual actors until RSS limit.
      # Pool cap set very high so LRU only kicks in near memory limit (not artificially early).
      # Embedded: ~2-5KB/actor so 200K actors fit in 2GB before LRU is needed.
      # WASM: much larger per-actor cost, cap at MAX_WASM_INSTANCES to avoid OOM during instantiation.
      local virtual_pool=200000
      [[ "$lang" != "rust-embedded" ]] && virtual_pool="$MAX_WASM_INSTANCES"
      # Restart server with the correct pool cap so PERF_MAX_VIRTUAL_POOL takes effect.
      _restart_embedded_server_with_pool "$virtual_pool"
      run_node_script "actor_capacity.js" "actor_capacity_node_${lang}_virtual" \
        "ACTOR_LANG=$lang" \
        "BASE_URL=$target_url" \
        "ACTOR_MODE=virtual" \
        "CONCURRENCY=500" \
        "MEMORY_LIMIT_MB=2048" \
        "MAX_DURATION_S=1800"
    else
      # Regular mode: no eviction, unique actors accumulate until RSS limit.
      _restart_embedded_server_with_pool 0
      run_node_script "actor_capacity.js" "actor_capacity_node_${lang}_regular" \
        "ACTOR_LANG=$lang" \
        "BASE_URL=$target_url" \
        "ACTOR_MODE=regular" \
        "CONCURRENCY=500" \
        "MEMORY_LIMIT_MB=2048" \
        "MAX_DURATION_S=1800"
    fi
  done
}

# In-process framework benchmark: no server, no HTTP. Always rebuilt (cargo skips an up-to-date
# build) so a stale binary never produces the numbers. Runs from a scratch directory so the
# repository's release.yaml (service links that need API keys) is not picked up.
run_bench() {
  local sections="${1:-$BENCH_SECTIONS}" actors="${2:-$BENCH_ACTORS}" max_rss="${3:-$(( MEM_LIMIT_MB * 85 / 100 ))}"
  local src="$LOAD_TEST_DIR/apps/rust/embedded/actor_bench"
  echo "Building actor_bench (release)..."
  CARGO_TARGET_DIR="$REPO_ROOT/target" cargo build --release --manifest-path "$src/Cargo.toml"
  local scratch; scratch="$(mktemp -d)"
  ( cd "$scratch" && PLEXSPACES_DISABLE_AUTH=1 TOKIO_WORKER_THREADS="$CPUS" PLEXSPACES_WORKER_THREADS="$CPUS" "$REPO_ROOT/target/release/actor_bench" \
      --sections "$sections" --messages "${BENCH_MESSAGES:-0}" --actors "$actors" --max-rss-mb "$max_rss" --out "$REPORT_DIR/bench.json" \
      2>"$REPORT_DIR/bench.stderr.log" ) | tee "$REPORT_DIR/bench.txt"
  rm -rf "$scratch"
}

# Every scenario also gets the cost of one actor and one mailbox: a short in-process measurement
# (FOOTPRINT_LEVELS from scenario.py, then idle and filled mailboxes) that runs before any server starts and
# is capped at a quarter of the memory budget. The report's "Cost of an actor" section reads it.
if [ "$MODE" != bench ] && [ "$NO_FOOTPRINT" -eq 0 ]; then
  echo "Measuring actor and mailbox footprint (--no-footprint skips this)..."
  run_bench footprint "$FOOTPRINT_LEVELS" "$(( MEM_LIMIT_MB / 4 ))" || echo "WARN: footprint measurement failed; the report will not show it"
fi

run_mode() {
case "$MODE" in
  bench)
    run_bench
    ;;
  echo)
    for lang in $RUN_LANGS; do
      lang_banner_start "$lang"
      run_lang_isolated "$lang" run_echo
      lang_banner_end "$lang"
    done
    ;;
  kv)
    for lang in $RUN_LANGS; do
      lang_banner_start "$lang"
      run_lang_isolated "$lang" _run_kv_for_lang
      lang_banner_end "$lang"
    done
    ;;
  spawn)
    _run_spawn_for_lang() {
      local lang="$1"
      if [[ "$lang" == "rust-embedded" ]]; then
        # Embedded: spawn unique actors continuously until RSS limit — no eviction, no pool cap.
        # This is the scalability proof: show how many actors the node can hold.
        test_type_banner "spawn/capacity (rust-embedded — accumulate actors until OOM)"
        _run_node_actor_capacity "$lang"
      else
        # WASM: bounded virtual pool k6 test (instantiation is expensive, cap to MAX_WASM_INSTANCES).
        test_type_banner "spawn/lifecycle (virtual — WASM bounded pool)"
        local _svus="$MAX_WASM_INSTANCES"
        run_k6 "spawn_lifecycle" "lifecycle_${lang}_virtual" \
          -e "LANG=$lang" -e "ACTOR_TYPE=virtual" -e "VUS=$_svus" -e "DURATION=$DURATION" \
          -e "MAX_WASM_INSTANCES=$MAX_WASM_INSTANCES"
      fi
    }
    for lang in $RUN_LANGS; do
      lang_banner_start "$lang"
      # Disable LRU eviction before server starts so actors accumulate without bound.
      [[ "$lang" == "rust-embedded" ]] && export PERF_MAX_VIRTUAL_POOL=0
      run_lang_isolated "$lang" _run_spawn_for_lang
      unset PERF_MAX_VIRTUAL_POOL
      lang_banner_end "$lang"
    done
    ;;
  ws-connections|ws-capacity)
    # Both scenarios run the Node.js ws_capacity.js: ramp WS connections to the memory limit.
    export PERF_MAX_VIRTUAL_POOL=0
    # The default /ws admission caps (256 per tenant) would stop the ramp long before memory does.
    export PERF_MAX_WS_SESSIONS="${PERF_MAX_WS_SESSIONS:-100000}"
    lang_banner_start "rust-embedded"
    run_lang_isolated "rust-embedded" _run_node_ws_capacity
    lang_banner_end "rust-embedded"
    ;;
  actor-capacity)
    # Node.js actor capacity test: spawn actors until RSS limit.
    # Regular pass: no eviction (PERF_MAX_VIRTUAL_POOL=0), accumulate to OOM.
    # Virtual pass: pool cap=200000, eager activation, accumulate to OOM.
    # _run_node_actor_capacity calls _restart_embedded_server_with_pool between passes.
    export PERF_MAX_VIRTUAL_POOL=0  # server starts with pool=0 for the first (regular) pass
    for lang in $RUN_LANGS; do
      lang_banner_start "$lang"
      run_lang_isolated "$lang" _run_node_actor_capacity
      lang_banner_end "$lang"
    done
    ;;
  max-actors)
    # embedded: full OOM ramp via _run_max_actors_for_lang (no eviction, runs to memory limit).
    # WASM: sanity check only (a few actors, verifies activation works).
    export PERF_MAX_VIRTUAL_POOL=0
    for lang in $RUN_LANGS; do
      lang_banner_start "$lang"
      run_lang_isolated "$lang" _run_max_actors_for_lang
      lang_banner_end "$lang"
    done
    ;;
  *)
    echo "Unknown mode: $MODE"; exit 1 ;;
esac
}

# One run, or --repeat N runs in rep-1 .. rep-N, each laid out like a single run.
if [ "$REPEAT" -gt 1 ]; then
  BASE_REPORT_DIR="$REPORT_DIR"
  for rep in $(seq 1 "$REPEAT"); do
    REPORT_DIR="$BASE_REPORT_DIR/rep-$rep"
    mkdir -p "$REPORT_DIR"
    cp "$BASE_REPORT_DIR/scenario.json" "$REPORT_DIR/"
    echo ""
    echo "═══ repetition $rep of $REPEAT ═══"
    run_mode
    python3 -I "$REPO_ROOT/load-test/reports/report.py" "$REPORT_DIR" >/dev/null || \
      echo "WARNING: report.py failed for repetition $rep; raw results are in $REPORT_DIR"
    "$REPO_ROOT/load-test/reports/build-index.sh" "$REPORT_DIR" 2>/dev/null || true
  done
  REPORT_DIR="$BASE_REPORT_DIR"
else
  run_mode
fi

# ─── Stop monitoring + profiling ─────────────────────────────────────────────
stop_monitoring
stop_profiling

# ─── Summary ─────────────────────────────────────────────────────────────────
echo ""
echo "╔═══════════════════════════════════════════════════════════════╗"
echo "║  Load test complete.                                          ║"
echo "╠═══════════════════════════════════════════════════════════════╣"
printf "║  Run ID:      %-47s║\n" "$RUN_ID"
printf "║  Report dir:  %-47s║\n" "$REPORT_DIR"

# RSS delta from metrics.csv — proves whether the server leaked memory
if [ -f "$REPORT_DIR/metrics.csv" ]; then
  printf "║  Metrics CSV: %-47s║\n" "$REPORT_DIR/metrics.csv"
  RSS_LINE=$(awk -F',' 'NR>1 && $4!="" {
      if ($4+0 > max) max=$4+0
      if (min=="" || $4+0 < min) min=$4+0
    } END {
      if (min!="") printf "embedded RSS: min=%.0fMB max=%.0fMB delta=%.0fMB", min, max, max-min
    }' "$REPORT_DIR/metrics.csv" 2>/dev/null || true)
  [ -n "$RSS_LINE" ] && printf "║  %-61s║\n" "$RSS_LINE"
fi

[ "$PROFILE" -eq 1 ] && \
  printf "║  Flamegraph:  %-47s║\n" "$REPORT_DIR/flamegraph-*/"
echo "╠═══════════════════════════════════════════════════════════════╣"
echo "║  Next steps:                                                  ║"
printf "║    Report:   %-49s║\n" "$REPORT_DIR/report.html"
echo "║    Compare:  bash load-test/reports/compare.sh \\             ║"
printf "║      <prev-run-dir> load-test-data/%-27s║\n" "$RUN_ID"
echo "╚═══════════════════════════════════════════════════════════════╝"

# Build per-run index for fast analysis
"$REPO_ROOT/load-test/reports/build-index.sh" "$REPORT_DIR" 2>/dev/null || true

# Report: the readable summary of this run, saved as report.html, report.md and report.txt; the text is printed.
python3 -I "$REPO_ROOT/load-test/reports/report.py" "$REPORT_DIR" || \
  echo "WARNING: report.py failed; raw results are in $REPORT_DIR"
if [ "${#FAILED_RUNS[@]}" -gt 0 ]; then
  echo "FAILED RUNS (k6 exited non-zero, e.g. a threshold was crossed): ${FAILED_RUNS[*]}"
  exit 1
fi
