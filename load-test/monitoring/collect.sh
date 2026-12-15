#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Collect PlexSpaces metrics every INTERVAL seconds during a load test.
#
# Polls:
#   /api/v1/dashboard/summary   — actor counts by type
#   OS process stats (ps)       — CPU %, RSS MB for plexspaces + perf_actor
#
# MEMORY WATCHDOG: If combined RSS (perf_actor, plexspaces, k6, actor_bench) exceeds
# MEM_LIMIT_MB, all k6 processes are killed and KILL_FILE is written.
# run.sh checks KILL_FILE before each new scenario and aborts the run.
#
# USAGE (called by run.sh automatically):
#   bash monitoring/collect.sh <embedded_url> <base_url> <output_csv> \
#                               [interval] [mem_limit_mb] [kill_file]
#
# Standalone:
#   bash load-test/monitoring/collect.sh http://localhost:8092 http://localhost:8091 /tmp/metrics.csv

set -euo pipefail

EMBEDDED_URL="${1:-http://localhost:8092}"
BASE_URL="${2:-http://localhost:8091}"
OUTPUT_CSV="${3:-./reports/metrics.csv}"
INTERVAL="${4:-5}"
MEM_LIMIT_MB="${5:-8192}"
KILL_FILE="${6:-}"

TENANT_HEADER="x-tenant-id: default"

mkdir -p "$(dirname "$OUTPUT_CSV")"

echo "timestamp,embedded_actors,main_actors,embedded_rss_mb,embedded_cpu_pct,main_rss_mb,main_cpu_pct,gen_server_count,emb_routing_avg_ms,emb_actor_proc_avg_ms,main_routing_avg_ms,main_actor_proc_avg_ms,msgs_processed_total,mailbox_accepted_total,mailbox_rejected_total,pending_asks,srv_processing_p50_us,srv_routing_p50_us" \
  > "$OUTPUT_CSV"

# ─── Helpers ─────────────────────────────────────────────────────────────────

fetch() {
  local url="$1"
  curl -sf -H "$TENANT_HEADER" "$url" 2>/dev/null || echo "{}"
}

# Exact RSS KB for a single PID using ps -o rss= (works on macOS and Linux).
# Falls back to 0 if the process is gone.
pid_rss_kb() {
  local pid="$1"
  [ -z "$pid" ] && echo "0" && return
  ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ' || echo "0"
}

# Exact RSS KB for all PIDs matching a name pattern (handles multi-process).
# Uses pgrep for reliable PID discovery, then ps -o rss= per PID.
pattern_rss_kb() {
  local pattern="$1"
  local total=0
  while IFS= read -r pid; do
    [ -z "$pid" ] && continue
    kb=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ' || echo "0")
    total=$(( total + ${kb:-0} ))
  done < <(pgrep -f "$pattern" 2>/dev/null || true)
  echo "$total"
}

# RSS MB + CPU% for a single PID
pid_stats() {
  local pid="$1"
  if [ -z "$pid" ]; then echo "0 0"; return; fi
  local line
  # Do NOT tr -d ' ' — that merges cpu and rss columns into one token
  line=$(ps -o pcpu=,rss= -p "$pid" 2>/dev/null || true)
  if [ -z "$line" ]; then echo "0 0"; return; fi
  local cpu rss_mb
  cpu=$(echo "$line" | awk '{print $1}')
  rss_mb=$(echo "$line" | awk '{printf "%.1f", $2/1024}')
  echo "${cpu:-0} ${rss_mb:-0}"
}

# RSS KB of the processes whose name is exactly $1 (not cargo or rustc command lines that merely
# mention it).
exact_rss_kb() {
  local total=0 pid kb
  for pid in $(pgrep -x "$1" 2>/dev/null); do
    kb=$(ps -o rss= -p "$pid" 2>/dev/null | tr -d ' ')
    total=$(( total + ${kb:-0} ))
  done
  echo "$total"
}

# RSS of everything the load test runs: the servers, k6 and the in-process benchmark.
combined_server_rss_mb() {
  local perf_kb plexspaces_kb k6_kb bench_kb
  perf_kb=$(pattern_rss_kb "perf_actor [0-9]")
  plexspaces_kb=$(pattern_rss_kb "plexspaces start")
  k6_kb=$(pattern_rss_kb "k6 run")
  bench_kb=$(exact_rss_kb "actor_bench")
  echo $(( (perf_kb + plexspaces_kb + k6_kb + bench_kb) / 1024 ))
}

# CPU of everything the load test runs, in percent of one core (ps, summed).
combined_cpu_pct() {
  local pid total=0 c
  for pid in $(pgrep -f "perf_actor [0-9]|plexspaces start|k6 run" 2>/dev/null) $(pgrep -x actor_bench 2>/dev/null); do
    c=$(ps -o pcpu= -p "$pid" 2>/dev/null | tr -d ' ')
    total=$(awk -v t="$total" -v c="${c:-0}" 'BEGIN{printf "%d", t + c}')
  done
  echo "$total"
}

kill_all_k6() {
  local reason="$1"
  printf "\n⚠ WATCHDOG: %s — killing k6 and node capacity scripts\n" "$reason" >&2
  pkill -9 -f "k6 run" 2>/dev/null || true
  pkill -9 -f "node.*actor_capacity" 2>/dev/null || true
  pkill -9 -f "node.*ws_capacity" 2>/dev/null || true
  [ -n "$KILL_FILE" ] && echo "$reason" > "$KILL_FILE"
}

# Machine guard: the load test must never push the machine into swap. The RSS limit above only
# counts the servers; this watches the whole machine. Swap in use is compared with the level at
# start (it may already be high from other programs). The run is stopped only when swap grew by
# SWAP_GROWTH_LIMIT_MB or more AND the load test itself holds at least SWAP_KILL_MIN_RSS_MB, so
# another program's swapping never aborts a harmless run.
SWAP_GROWTH_LIMIT_MB="${SWAP_GROWTH_LIMIT_MB:-1024}"
SWAP_KILL_MIN_RSS_MB="${SWAP_KILL_MIN_RSS_MB:-2048}"

swap_used_mb() {
  if [ -r /proc/meminfo ]; then
    awk '/SwapTotal/{t=$2} /SwapFree/{f=$2} END{printf "%d", (t-f)/1024}' /proc/meminfo
  else
    sysctl -n vm.swapusage 2>/dev/null | awk '{for(i=1;i<=NF;i++) if($i=="used") {gsub("M","",$(i+2)); printf "%d", $(i+2)}}'
  fi
}
SWAP_BASE_MB="$(swap_used_mb)"
CPU_OVER=0

# Stops everything the load test started: the load generators and the servers under test.
kill_load_test() {
  kill_all_k6 "$1"
  pkill -9 -x actor_bench 2>/dev/null || true
  pkill -9 -f "perf_actor [0-9]" 2>/dev/null || true
}

# ─── Main loop ────────────────────────────────────────────────────────────────

printf "Monitoring → %s (every %ss, mem limit %sMB)\nPress Ctrl-C to stop.\n" \
  "$OUTPUT_CSV" "$INTERVAL" "$MEM_LIMIT_MB" >&2

while true; do
  TS="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

  EMB_JSON="$(fetch "$EMBEDDED_URL/api/v1/dashboard/summary")"
  MAIN_JSON="$(fetch "$BASE_URL/api/v1/dashboard/summary")"
  EMB_SVC_JSON="$(fetch "$EMBEDDED_URL/api/v1/dashboard/local-recorder-summary")"
  MAIN_SVC_JSON="$(fetch "$BASE_URL/api/v1/dashboard/local-recorder-summary")"

  # Actor counts via jq; fall back to 0 on parse failure
  EMB_ACTORS=$(echo "$EMB_JSON"  | jq '[.actors_by_type // {} | to_entries[].value] | add // 0' 2>/dev/null || echo 0)
  MAIN_ACTORS=$(echo "$MAIN_JSON" | jq '[.actors_by_type // {} | to_entries[].value] | add // 0' 2>/dev/null || echo 0)
  GEN_SERVER_COUNT=$(echo "$EMB_JSON" | jq '.actors_by_type.gen_server // 0' 2>/dev/null || echo 0)

  # Server-side latency metrics from Prometheus recorder summary
  EMB_ROUTING_AVG=$(echo "$EMB_SVC_JSON"  | jq '.message_routing_latency_avg_ms // 0 | . * 100 | round / 100' 2>/dev/null || echo 0)
  EMB_ACTOR_AVG=$(echo "$EMB_SVC_JSON"    | jq '.actor_message_processing_latency_avg_ms // 0 | . * 100 | round / 100' 2>/dev/null || echo 0)
  MAIN_ROUTING_AVG=$(echo "$MAIN_SVC_JSON" | jq '.message_routing_latency_avg_ms // 0 | . * 100 | round / 100' 2>/dev/null || echo 0)
  MAIN_ACTOR_AVG=$(echo "$MAIN_SVC_JSON"   | jq '.actor_message_processing_latency_avg_ms // 0 | . * 100 | round / 100' 2>/dev/null || echo 0)

  # Use pgrep + ps -o rss= for accurate per-process RSS (not pattern column parsing)
  EMB_PID=$(pgrep -f "perf_actor [0-9]" 2>/dev/null | head -1 || true)
  EMB_STATS=$(pid_stats "$EMB_PID")
  EMB_CPU=$(echo "$EMB_STATS" | awk '{print $1}')
  EMB_RSS=$(echo "$EMB_STATS" | awk '{printf "%.1f", $2}')

  MAIN_PID=$(pgrep -f "plexspaces start" 2>/dev/null | head -1 || true)
  MAIN_STATS=$(pid_stats "$MAIN_PID")
  MAIN_CPU=$(echo "$MAIN_STATS" | awk '{print $1}')
  MAIN_RSS=$(echo "$MAIN_STATS" | awk '{printf "%.1f", $2}')

  # The node's own counters and timers (the same table the snapshots hold), one row per sample.
  SRV_METRICS=$(fetch "$EMBEDDED_URL/api/v1/dashboard/metrics-table" | jq -r '
    def total(n; o): [.metrics[]? | select(.name == n and (o == null or .labels.outcome == o)) | .value] | add // 0;
    def q50us(n): ([.metrics[]? | select(.name == n and .labels.quantile == "0.5" and (.labels.namespace // "") != "__other__") | .value] | max // 0) * 1000000 | round;
    [total("plexspaces_actor_messages_processed_total"; null), total("plexspaces_mailbox_enqueue_total"; "accepted"),
     total("plexspaces_mailbox_enqueue_total"; "rejected"), total("plexspaces_actor_pending_asks_inflight"; null),
     q50us("plexspaces_actor_message_processing_duration_seconds"), q50us("plexspaces_actor_message_routing_duration_seconds")]
    | map(floor) | join(",")' 2>/dev/null || echo "0,0,0,0,0,0")
  [ -z "$SRV_METRICS" ] && SRV_METRICS="0,0,0,0,0,0"

  echo "$TS,$EMB_ACTORS,$MAIN_ACTORS,$EMB_RSS,$EMB_CPU,$MAIN_RSS,$MAIN_CPU,$GEN_SERVER_COUNT,$EMB_ROUTING_AVG,$EMB_ACTOR_AVG,$MAIN_ROUTING_AVG,$MAIN_ACTOR_AVG,$SRV_METRICS" \
    >> "$OUTPUT_CSV"

  # ── Watchdog ────────────────────────────────────────────────────────────────
  TOTAL_RSS=$(combined_server_rss_mb)
  if [ "$TOTAL_RSS" -ge "$MEM_LIMIT_MB" ] 2>/dev/null; then
    kill_all_k6 "total load-test RSS ${TOTAL_RSS}MB >= limit ${MEM_LIMIT_MB}MB"
    MEM_LIMIT_MB=999999   # self-disarm; keep monitoring alive for the final report
  fi

  # CPU budget (CPU_LIMIT_PCT from run.sh, default 8 cores): three samples in a row above it.
  CPU_NOW=$(combined_cpu_pct)
  if [ "$CPU_NOW" -gt "${CPU_LIMIT_PCT:-800}" ] 2>/dev/null; then
    CPU_OVER=$(( CPU_OVER + 1 ))
    if [ "$CPU_OVER" -ge 3 ]; then
      kill_load_test "load test CPU ${CPU_NOW}% above its budget of ${CPU_LIMIT_PCT:-800}% for 3 samples"
      CPU_LIMIT_PCT=999999999
    fi
  else
    CPU_OVER=0
  fi

  SWAP_NOW=$(swap_used_mb)
  if [ -n "$SWAP_NOW" ] && [ -n "$SWAP_BASE_MB" ] \
     && [ $(( SWAP_NOW - SWAP_BASE_MB )) -ge "$SWAP_GROWTH_LIMIT_MB" ] \
     && [ "$TOTAL_RSS" -ge "$SWAP_KILL_MIN_RSS_MB" ]; then
    kill_load_test "machine swap grew $(( SWAP_NOW - SWAP_BASE_MB ))MB since start (limit ${SWAP_GROWTH_LIMIT_MB}MB) while the load test holds ${TOTAL_RSS}MB"
    SWAP_GROWTH_LIMIT_MB=999999999
  fi

  printf "\r[%s] actors: emb=%s main=%s | CPU: emb=%s%% main=%s%% | RSS: emb=%sMB main=%sMB | routing: emb=%sms main=%sms | actor_proc: emb=%sms main=%sms | total_rss=%sMB/%sMB" \
    "$TS" "$EMB_ACTORS" "$MAIN_ACTORS" "$EMB_CPU" "$MAIN_CPU" "$EMB_RSS" "$MAIN_RSS" \
    "$EMB_ROUTING_AVG" "$MAIN_ROUTING_AVG" "$EMB_ACTOR_AVG" "$MAIN_ACTOR_AVG" \
    "$TOTAL_RSS" "$MEM_LIMIT_MB" >&2

  sleep "$INTERVAL"
done
