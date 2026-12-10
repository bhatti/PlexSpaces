#!/bin/bash
# Test Rate Limiter - Sliding Window Rate Limiting Service (Go WASM)
#
# Usage: ./test.sh [HTTP_PORT]
#   HTTP_PORT: PlexSpaces HTTP gateway port (default: 8091)
#
# Prerequisites: Start PlexSpaces node first:
#   PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem cargo run -p plexspaces-cli -- start --node-id test-node --listen-addr 0.0.0.0:8091
# (HTTP gateway will be on 8091 + 1 = 8091)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WASM_FILE="$SCRIPT_DIR/rate_limiter.wasm"
CONFIG_FILE="$SCRIPT_DIR/app-config.toml"
HTTP_PORT="${1:-${HTTP_PORT:-8091}}"

GREEN='\033[0;32m'
YELLOW='\033[1;33m'
RED='\033[0;31m'
CYAN='\033[0;36m'
BOLD='\033[1m'
NC='\033[0m'

# Single deploy key and actor HTTP namespace.
#
# Root cause when they diverge: resolve_wasm_namespace() uses ApplicationSpec.namespace, then
# request context namespace, then deploy `name` (see application_service.rs). With an empty spec
# namespace and typical curl (no x-namespace), WASM actors register under `name`, NOT under
# application_id. /api/v1/actors/{namespace}/... must use that same namespace — so keep
# application_id and name identical (app-id maps to namespace).
APP_ID="erlang-otp-rl"
MAX_REQUESTS=100
WINDOW_MS=60000
BATCH_SIZE=5000



# Auto-generate JWT if not provided
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
if [ -z "${PLEXSPACES_TEST_TOKEN:-}" ] && [ -f "$REPO_ROOT/scripts/gen-test-jwt.sh" ]; then
  source ~/venv/bin/activate 2>/dev/null || true
  echo "Generating JWT token..."
  JWT_OUTPUT="$(PLEXSPACES_JWT_PRIVATE_KEY_FILE="$REPO_ROOT/certs/jwt-es256.pem" "$REPO_ROOT/scripts/gen-test-jwt.sh")" || { echo "ERROR: gen-test-jwt.sh failed"; exit 1; }
  eval "$JWT_OUTPUT"
  if [ -z "${PLEXSPACES_TEST_TOKEN:-}" ]; then
    echo "ERROR: gen-test-jwt.sh failed to set PLEXSPACES_TEST_TOKEN"
    echo "Output was: $JWT_OUTPUT"
    exit 1
  fi
fi
export AUTH_HEADER=""
if [ -n "${PLEXSPACES_TEST_TOKEN:-}" ]; then
  AUTH_HEADER="Authorization: Bearer $PLEXSPACES_TEST_TOKEN"
fi

echo "================================================================"
echo "  Erlang/OTP Rate Limiter - Sliding Window"
echo "  PlexSpaces Go WASM App"
echo "================================================================"
echo ""
echo "Configuration:"
echo "  HTTP Gateway:   localhost:$HTTP_PORT"
echo "  Window:         ${WINDOW_MS}ms ($(( WINDOW_MS / 1000 ))s)"
echo "  Max requests:   $MAX_REQUESTS per window"
echo "  Batch test:     $BATCH_SIZE requests"
echo ""

# Build if needed
if [ ! -f "$WASM_FILE" ] || find "$SCRIPT_DIR" -maxdepth 3 \( -name '*.go' -o -name '*.py' -o -name '*.rs' -o -name '*.ts' -o -name 'Cargo.toml' \) -newer "$WASM_FILE" -print -quit 2>/dev/null | grep -q .; then
    echo "Building WASM actor..."
    chmod +x "$SCRIPT_DIR/build.sh"
    "$SCRIPT_DIR/build.sh" || { echo -e "${RED}Build failed${NC}"; exit 1; }
    echo ""
fi

# Check node
echo "Step 1: Check node status"
echo "----------------------------------------------------------------"
trap 'rm -f "${APP_ZIP:-}"' EXIT
APP_ZIP="$(mktemp).zip"
rm -f "$APP_ZIP"
zip -j "$APP_ZIP" "$WASM_FILE" "$CONFIG_FILE" >/dev/null
HTTP_CHECK=$(curl -s -o /dev/null -w "%{http_code}" "http://localhost:$HTTP_PORT/" 2>/dev/null) || HTTP_CHECK="000"
if [ "$HTTP_CHECK" = "000" ]; then
    echo -e "${RED}Cannot connect to node at localhost:$HTTP_PORT${NC}"
    echo "Start node first: PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem cargo run -p plexspaces-cli -- start --node-id test-node --listen-addr 0.0.0.0:$((HTTP_PORT - 1))"
    exit 1
fi
echo -e "${GREEN}Node is running${NC}"
echo ""


# Deploy
echo "Step 2: Deploy rate limiter actor"
echo "----------------------------------------------------------------"

"$SCRIPT_DIR/undeploy.sh" "$HTTP_PORT"
sleep 1

_deployed=0
for _attempt in 1 2 3; do
DEPLOY_OUT=$(curl -s -w "\n%{http_code}" -X POST "http://localhost:$HTTP_PORT/api/v1/applications/deploy" \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
    -F "application_id=$APP_ID" \
    -F "name=$APP_ID" \
    -F "version=1.0.0" \
    -F "app_file=@$APP_ZIP" 2>&1) || true
  HTTP_CODE=$(echo "$DEPLOY_OUT" | tail -n1)
  RESPONSE=$(echo "$DEPLOY_OUT" | sed '$d')
  if [ "$HTTP_CODE" = "200" ] && echo "$RESPONSE" | grep -qE '"success"[[:space:]]*:[[:space:]]*true'; then
    _deployed=1
    break
  fi
  echo "  Deploy attempt $_attempt failed, retrying in 3s..."
  sleep 3
done
if [ "$_deployed" -eq 0 ]; then
  echo -e "${RED}Deploy failed: $RESPONSE${NC}"
  exit 1
fi

if echo "$RESPONSE" | grep -qi '"success":\s*true'; then
    echo -e "${GREEN}Deployed $APP_ID${NC}"
    echo "  - Rate limiter: rate-limiter"
else
    echo -e "${RED}Deploy failed: $RESPONSE${NC}"
    exit 1
fi
echo ""
sleep 2

# Helper
send_op() {
    local actor="$1"
    local payload="$2"
    local timeout="${3:-60}"
    curl -s --max-time "$timeout" -X POST "http://localhost:$HTTP_PORT/api/v1/actors/$APP_ID/$actor/ask?timeout=$timeout" \
        -H "Content-Type: application/json" \
        ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
        -d "$payload" 2>/dev/null || echo '{"error":"timeout"}'
}

# Verify actor
echo "Step 3: Verify rate limiter actor"
echo "----------------------------------------------------------------"

RL_RESP=$(send_op "rate-limiter" '{"op":"stats"}')
if echo "$RL_RESP" | grep -q '"status":"ok"'; then
    echo -e "  ${GREEN}Rate limiter actor OK${NC}"
else
    echo -e "  ${RED}Rate limiter failed: $RL_RESP${NC}"
    exit 1
fi
echo ""

# Test single client rate limiting
echo "Step 4: Single Client Rate Limiting Test"
echo "----------------------------------------------------------------"
echo ""

echo "  Sending $MAX_REQUESTS requests (should all be allowed)..."
ALLOWED=0
DENIED=0
for i in $(seq 1 $MAX_REQUESTS); do
    RESP=$(send_op "rate-limiter" "{\"op\":\"check_rate\",\"client_id\":\"test-client-1\"}" 5)
    if echo "$RESP" | grep -q '"allowed":true'; then
        ALLOWED=$((ALLOWED + 1))
    else
        DENIED=$((DENIED + 1))
    fi
done

echo -e "  ${GREEN}Allowed: $ALLOWED${NC}  ${RED}Denied: $DENIED${NC}"

if [ "$ALLOWED" -eq "$MAX_REQUESTS" ] && [ "$DENIED" -eq 0 ]; then
    echo -e "  ${GREEN}PASS: All $MAX_REQUESTS requests allowed${NC}"
else
    echo -e "  ${YELLOW}WARN: Expected $MAX_REQUESTS allowed, got $ALLOWED${NC}"
fi
echo ""

# Test rate limit enforcement
echo "  Sending 10 more requests (should be denied)..."
DENIED_COUNT=0
for i in $(seq 1 10); do
    RESP=$(send_op "rate-limiter" "{\"op\":\"check_rate\",\"client_id\":\"test-client-1\"}" 5)
    if echo "$RESP" | grep -q '"allowed":false'; then
        DENIED_COUNT=$((DENIED_COUNT + 1))
    fi
done

echo -e "  ${RED}Denied: $DENIED_COUNT/10${NC}"
if [ "$DENIED_COUNT" -eq 10 ]; then
    echo -e "  ${GREEN}PASS: Rate limit enforced${NC}"
else
    echo -e "  ${YELLOW}WARN: Expected 10 denied, got $DENIED_COUNT${NC}"
fi
echo ""

# Test client isolation
echo "Step 5: Client Isolation Test"
echo "----------------------------------------------------------------"

RESP=$(send_op "rate-limiter" '{"op":"check_rate","client_id":"test-client-2"}' 5)
if echo "$RESP" | grep -q '"allowed":true'; then
    echo -e "  ${GREEN}PASS: Different client has independent limit${NC}"
else
    echo -e "  ${RED}FAIL: Client isolation broken${NC}"
fi
echo ""

# Batch benchmark
echo "Step 6: Batch Benchmark ($BATCH_SIZE requests across 50 clients)"
echo "----------------------------------------------------------------"
echo ""

BENCH_START=$(date +%s%N)

BATCH_RESP=$(send_op "rate-limiter" "{\"op\":\"check_rate_batch\",\"client_id\":\"bench\",\"count\":$BATCH_SIZE}" 120)

BENCH_END=$(date +%s%N)
WALL_MS=$(( (BENCH_END - BENCH_START) / 1000000 ))

if echo "$BATCH_RESP" | grep -q '"status":"ok"'; then
    echo "$BATCH_RESP" | python3 -c "
import sys, json
d = json.load(sys.stdin)
p = d.get('payload', d)
if isinstance(p, str):
    p = json.loads(p)
total = p.get('total_requests', 0)
allowed = p.get('allowed', 0)
denied = p.get('denied', 0)
dur = p.get('duration_ms', 0)
ops = p.get('ops_per_sec', 0)
clients = p.get('unique_clients', 0)
if isinstance(dur, str): dur = float(dur)
if isinstance(ops, str): ops = float(ops)
print(f'  Total requests:  {total}')
print(f'  Allowed:         {allowed}')
print(f'  Denied:          {denied}')
print(f'  Unique clients:  {clients}')
print(f'  Duration:        {dur:.1f}ms')
print(f'  Throughput:      {ops:,.0f} ops/sec')
" 2>/dev/null || echo "  (Could not parse batch results)"
else
    echo -e "  ${RED}Batch benchmark failed: $BATCH_RESP${NC}"
fi
echo ""

# Get final stats
echo "Step 7: Final Statistics & Benchmarks"
echo "================================================================"
echo ""

STATS_RESP=$(send_op "rate-limiter" '{"op":"stats"}')

if echo "$STATS_RESP" | grep -q '"status":"ok"'; then
    echo "$STATS_RESP" | python3 -c "
import sys, json
d = json.load(sys.stdin)
p = d.get('payload', d)
if isinstance(p, str):
    p = json.loads(p)
config = p.get('config', {})
counters = p.get('counters', {})
bench = p.get('benchmarks', {})

print('  Rate Limit Configuration')
print('  ────────────────────────────────────────────')
print(f'  Window:              {config.get(\"window_ms\", 0)}ms')
print(f'  Max requests:        {config.get(\"max_requests\", 0)} per window')
print()
print('  Counters')
print('  ────────────────────────────────────────────')
print(f'  Total checks:        {counters.get(\"total_checks\", 0):,}')
print(f'  Total allowed:       {counters.get(\"total_allowed\", 0):,}')
print(f'  Total denied:        {counters.get(\"total_denied\", 0):,}')
deny_rate = counters.get('deny_rate_pct', 0)
if isinstance(deny_rate, str): deny_rate = float(deny_rate)
print(f'  Deny rate:           {deny_rate:.1f}%')
print(f'  Active clients:      {counters.get(\"active_clients\", 0)}')
print()
print('  Benchmarks')
print('  ────────────────────────────────────────────')
total_ms = bench.get('total_ms', 0)
compute_ms = bench.get('compute_ms', 0)
coord_ms = bench.get('coord_ms', 0)
ops = bench.get('ops_per_sec', 0)
gran = bench.get('granularity', 0)
mem = bench.get('memory_kb', 0)
entries = bench.get('entries_total', 0)
if isinstance(total_ms, str): total_ms = float(total_ms)
if isinstance(compute_ms, str): compute_ms = float(compute_ms)
if isinstance(coord_ms, str): coord_ms = float(coord_ms)
if isinstance(ops, str): ops = float(ops)
if isinstance(gran, str): gran = float(gran)
if isinstance(mem, str): mem = float(mem)
compute_pct = bench.get('compute_pct', 0)
coord_pct = bench.get('coord_pct', 0)
if isinstance(compute_pct, str): compute_pct = float(compute_pct)
if isinstance(coord_pct, str): coord_pct = float(coord_pct)
print(f'  Total time:          {total_ms:.1f}ms')
print(f'  Compute time:        {compute_ms:.1f}ms ({compute_pct:.1f}%)')
print(f'  Coordination time:   {coord_ms:.1f}ms ({coord_pct:.1f}%)')
print(f'  Granularity:         {gran:.1f}x (compute/coordinate)')
print(f'  Throughput:          {ops:,.0f} ops/sec')
print(f'  Memory:              {mem:.1f} KB ({entries} window entries)')
" 2>/dev/null || echo "  (Could not parse stats)"
else
    echo -e "  ${RED}Stats failed: $STATS_RESP${NC}"
fi

echo ""
echo -e "${BOLD}Wall clock time: ${WALL_MS}ms${NC}"
echo ""
echo "================================================================"
echo -e "  ${GREEN}Erlang/OTP Rate Limiter Test Complete${NC}"
echo "================================================================"
