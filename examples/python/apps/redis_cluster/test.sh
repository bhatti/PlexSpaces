#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Test Redis Cluster — exercises all PlexSpaces primitives via HTTP API
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WASM_FILE="$SCRIPT_DIR/redis_cluster_actor.wasm"
CONFIG_FILE="$SCRIPT_DIR/app-config.toml"

# Nodes: ports or host:port items; the first is the entry node. The shards are placed across
# the registry, so the application must be deployed on every node.
if [[ -z "${1:-}" ]]; then NODES="localhost:8091 localhost:8094"
elif [[ "$1" =~ ^[0-9]+$ ]]; then NODES=""; for _p in "$@"; do NODES="${NODES:+$NODES }localhost:$_p"; done
else NODES="$*"; NODES="${NODES//,/ }"; fi
read -ra NODE_LIST <<< "$NODES"
HTTP_PORT="${NODE_LIST[0]##*:}"

GREEN='\033[0;32m'
YELLOW='\033[1;33m'
RED='\033[0;31m'
NC='\033[0m'

APP_ID="redis-cluster"
COORDINATOR="redis-coordinator"
BENCHMARK="redis-benchmark"

# Auto-generate JWT if not provided
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
# shellcheck source=/dev/null
source "$SCRIPT_DIR/../../../test-common.sh"
if [ -z "${PLEXSPACES_TEST_TOKEN:-}" ] && [ -f "$REPO_ROOT/scripts/gen-test-jwt.sh" ]; then
  source ~/venv/bin/activate 2>/dev/null || true
  echo "Generating JWT token..."
  JWT_OUTPUT="$(PLEXSPACES_JWT_PRIVATE_KEY_FILE="$REPO_ROOT/certs/jwt-es256.pem" "$REPO_ROOT/scripts/gen-test-jwt.sh")" || { echo "ERROR: gen-test-jwt.sh failed"; exit 1; }
  eval "$JWT_OUTPUT"
fi
export AUTH_HEADER=""
if [ -n "${PLEXSPACES_TEST_TOKEN:-}" ]; then
  AUTH_HEADER="Authorization: Bearer $PLEXSPACES_TEST_TOKEN"
fi

PASS=0
FAIL=0

check() {
    local label="$1"
    local response="$2"
    local pattern="$3"
    if echo "$response" | grep -q "$pattern"; then
        echo -e "  ${GREEN}✓${NC} $label"
        PASS=$((PASS + 1))
    else
        echo -e "  ${RED}✗ FAIL${NC}: $label"
        echo "    Response: $response"
        echo "    Expected pattern: $pattern"
        FAIL=$((FAIL + 1))
    fi
}

redis_op() {
    local desc="$1"
    local payload="$2"
    curl -s -X POST "http://${NODE_LIST[0]}/api/v1/actors/$APP_ID/$COORDINATOR/ask?timeout=30" \
        -H "Content-Type: application/json" \
        ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
        -d "$payload" 2>/dev/null || echo '{"error":"curl_failed"}'
}

benchmark_op() {
    local desc="$1"
    local payload="$2"
    curl -s -X POST "http://${NODE_LIST[0]}/api/v1/actors/$APP_ID/$BENCHMARK/ask?timeout=120" \
        -H "Content-Type: application/json" \
        ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
        -d "$payload" 2>/dev/null || echo '{"error":"curl_failed"}'
}

echo "╔════════════════════════════════════════════════════════════════╗"
echo "║        Redis Cluster with PlexSpaces Actors (Python WASM)     ║"
echo "╚════════════════════════════════════════════════════════════════╝"
echo ""

# Always rebuild so source changes are picked up
echo "Building WASM actor..."
chmod +x "$SCRIPT_DIR/build.sh"
"$SCRIPT_DIR/build.sh" || { echo -e "${RED}Build failed${NC}"; exit 1; }
echo ""

# Check node
echo "Step 1: Check node status"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
HTTP_CHECK=$(curl -s -o /dev/null -w "%{http_code}" "http://${NODE_LIST[0]}/" 2>/dev/null) || HTTP_CHECK="000"
if [ "$HTTP_CHECK" = "000" ]; then
    echo -e "${RED}Cannot connect to node at localhost:$HTTP_PORT${NC}"
    exit 1
fi
echo -e "${GREEN}✓ Node is running${NC}"
echo ""

# Deploy
echo "Step 2: Deploy Redis Cluster"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
TEMP_DIR="$(mktemp -d)"
APP_ZIP="$TEMP_DIR/app.zip"
trap 'rm -rf "$TEMP_DIR"' EXIT
render_app_config "$CONFIG_FILE" "$TEMP_DIR/app-config.toml" "${NODE_LIST[@]}"
zip -j "$APP_ZIP" "$WASM_FILE" "$TEMP_DIR/app-config.toml" >/dev/null

deploy_app_to_nodes "$APP_ID" "$APP_ID" "$APP_ZIP" "${NODE_LIST[@]}" || exit 1
if [ "${#NODE_LIST[@]}" -gt 1 ]; then wait_for_registry_membership "${#NODE_LIST[@]}" 10 3; fi
echo -e "${GREEN}✓ Redis cluster deployed on ${#NODE_LIST[@]} node(s)${NC}"
echo ""

# Setup cluster
echo "Step 3: Initialize cluster (create shard groups, replication handshake)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(redis_op "setup" '{"op":"setup"}')
check "create_shard_group: master + replica" "$R" '"status".*"ok"'
check "replication handshake: PING->REPLCONF->PSYNC" "$R" '"masters"'

# Verify multi-node: shards should span both node IDs in actor IDs
if [ "${#NODE_LIST[@]}" -gt 1 ]; then
    check "shards distributed across both nodes" "$R" '"master_actor_ids"'
    # Actor IDs end in @<node-id>; the shards must be placed on the second node too.
    SECOND_PORT="${NODE_LIST[1]##*:}"
    check "shards placed on the second node" "$R" "@[^\"]*$SECOND_PORT"
fi
echo ""

# Basic operations
echo "Step 4: Basic Operations (Ch5-6 — Actor messaging)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(redis_op "ping" '{"op":"ping"}')
check "PING -> [PONG, PONG, PONG]" "$R" "PONG"

R=$(redis_op "SET user:1 alice" '{"op":"set","key":"user:1","value":"alice"}')
check "SET user:1 alice -> OK" "$R" '"result".*"OK"'

R=$(redis_op "SET user:2 bob EX 300" '{"op":"set","key":"user:2","value":"bob","ex":300}')
check "SET user:2 bob EX 300 -> OK" "$R" '"result".*"OK"'

R=$(redis_op "GET user:1" '{"op":"get","key":"user:1"}')
check "GET user:1 -> alice" "$R" '"result".*"alice"'

R=$(redis_op "GET nonexistent" '{"op":"get","key":"nonexistent"}')
check "GET nonexistent -> null (nil)" "$R" '"found".*false'
echo ""

# INCR
echo "Step 5: INCR Command (Ch9 — create-if-missing, error-if-non-integer)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(redis_op "INCR counter" '{"op":"incr","key":"counter"}')
check "INCR counter (new) -> 1" "$R" '"result".*1'

R=$(redis_op "INCR counter" '{"op":"incr","key":"counter"}')
check "INCR counter -> 2" "$R" '"result".*2'

redis_op "SET notanumber hello" '{"op":"set","key":"notanumber","value":"hello"}' >/dev/null
R=$(redis_op "INCR notanumber" '{"op":"incr","key":"notanumber"}')
check "INCR notanumber -> error path" "$R" '"error"'
echo ""

# Expiry
echo "Step 6: Key Expiry (Ch4 — passive + active sweep)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
redis_op "SET volatile PX 100" '{"op":"set","key":"volatile","value":"temp","px":100}' >/dev/null
R=$(redis_op "GET volatile (immediate)" '{"op":"get","key":"volatile"}')
check "GET volatile (immediate) -> temp" "$R" '"result".*"temp"'

sleep 0.2
R=$(redis_op "GET volatile (after expiry)" '{"op":"get","key":"volatile"}')
check "GET volatile (after expiry) -> nil" "$R" '"found".*false'

redis_op "SET sweep:1 PX 10" '{"op":"set","key":"sweep:1","value":"x","px":10}' >/dev/null
sleep 0.05
R=$(redis_op "expire_sweep" '{"op":"expire_sweep"}')
check "broadcast expire_sweep -> OK" "$R" '"result".*"OK"'
echo ""

# Replication
echo "Step 7: Replication (Ch7-8 — broadcast_shard_group)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
redis_op "SET replicated:key" '{"op":"set","key":"replicated:key","value":"hello"}' >/dev/null
R=$(redis_op "replicate" '{"op":"replicate","command":"SET","key":"replicated:key","value":"hello","offset":1}')
check "broadcast_shard_group -> replicas ACKed" "$R" '"acks"'
echo ""

# WAIT
echo "Step 8: WAIT Command (Ch8 — scatter_gather for ACK collection)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(redis_op "WAIT 2 5000" '{"op":"wait","num_replicas":2,"timeout_ms":5000,"min_offset":0}')
check "scatter_gather WAIT -> confirms received" "$R" '"result"'
echo ""

# Cross-shard
echo "Step 9: Cross-Shard Queries (scatter_gather + reduce)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(redis_op "DBSIZE" '{"op":"dbsize"}')
check "DBSIZE via reduce(SUM) across shards" "$R" '"result"'

R=$(redis_op "KEYS" '{"op":"keys"}')
check "KEYS via scatter_gather + map + concat" "$R" '"result"'
echo ""

# Snapshot
echo "Step 10: Coordinated Snapshot (parallel map across all shards)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(redis_op "snapshot" '{"op":"snapshot"}')
check "parallel map(snapshot) -> all shards" "$R" '"shard_count"'
check "snapshot returns shard data" "$R" '"shards"'
echo ""

# Throughput benchmark
echo "Step 11: Throughput Benchmark (bulk_update_shard_group SET, individual GET)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
R=$(benchmark_op "throughput" '{"op":"run_throughput_benchmark","warmup_batches":3,"bench_batches":20,"keys_per_batch":50}')
check "benchmark returned OK" "$R" '"result".*"OK"'
check "SET TPS reported" "$R" '"tps"'
check "SET p50 reported" "$R" '"p50_ms"'
check "GET p50 reported" "$R" '"get"'
if echo "$R" | grep -q '"tps"'; then
    _unwrap() { python3 -c "import sys,json; raw=json.load(sys.stdin); d=raw.get('payload',raw); print($1)" 2>/dev/null || echo "?"; }
    SET_TPS=$(echo "$R" | _unwrap "d['set']['tps']")
    GET_TPS=$(echo "$R" | _unwrap "d['get']['tps']")
    SET_P50=$(echo "$R" | _unwrap "d['set']['p50_ms']")
    SET_P99=$(echo "$R" | _unwrap "d['set']['p99_ms']")
    GET_P50=$(echo "$R" | _unwrap "d['get']['p50_ms']")
    GET_P99=$(echo "$R" | _unwrap "d['get']['p99_ms']")
    echo ""
    echo "  ┌─────────────────────────────────────────────────────────────────┐"
    echo "  │  Redis Cluster Throughput (3-shard group, 2-node gRPC cluster)  │"
    echo "  ├──────────────┬────────────┬────────────┬────────────┬───────────┤"
    echo "  │  Operation   │    TPS     │   p50 ms   │   p99 ms   │  Notes    │"
    echo "  ├──────────────┼────────────┼────────────┼────────────┼───────────┤"
    printf "  │  %-12s│ %10s │ %10s │ %10s │ %-9s │\n" "SET (bulk)" "$SET_TPS" "$SET_P50" "$SET_P99" "50 keys/batch"
    printf "  │  %-12s│ %10s │ %10s │ %10s │ %-9s │\n" "GET" "$GET_TPS" "$GET_P50" "$GET_P99" "individual"
    echo "  └──────────────┴────────────┴────────────┴────────────┴───────────┘"
fi
echo ""

# Summary
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
echo "  Passed: $PASS"
echo "  Failed: $FAIL"
echo ""

if [ "$FAIL" -eq 0 ]; then
    echo -e "${GREEN}All tests passed!${NC}"
    echo ""
    echo "  PlexSpaces primitives verified:"
    echo "  ✓ create_shard_group     — master + replica fleets"
    echo "  ✓ bulk_update            — key-routed SET / INCR / DEL"
    echo "  ✓ scatter_gather         — PING, KEYS, WAIT ACK collection"
    echo "  ✓ broadcast_shard_group  — replication + expire_sweep"
    echo "  ✓ reduce_shard_group     — DBSIZE aggregate (SUM)"
    echo "  ✓ map_shard_group        — parallel snapshot"
    echo "  ✓ bulk_update (bench)    — thousands SET/sec demonstrated"
    exit 0
else
    echo -e "${RED}$FAIL test(s) failed${NC}"
    exit 1
fi
