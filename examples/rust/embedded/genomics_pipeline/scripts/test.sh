#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# End-to-end check of the four-node genomics-pipeline cluster (authentication ON):
#   1. start the nodes one at a time (scripts/multi_node_start.sh)
#   2. every node answers /ready without a token
#   3. a request without a token is 401; with a token the metrics endpoint is 200
#   4. node 1 connected to all three seed nodes
#   5. every node runs exactly the worker pools of its app-nodeN.toml
#   6. stop the nodes (SIGTERM) and verify every node logged a complete shutdown
# Every check is a hard failure (exit 1).
#
# Usage: scripts/test.sh            (PROFILE=debug scripts/test.sh for a debug build)

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
REPO_ROOT="$(cd "$PROJECT_DIR/../../../.." && pwd)"
RUN_DIR="${GENOMICS_RUN_DIR:-/tmp/genomics-pipeline}"
export GENOMICS_RUN_DIR="$RUN_DIR"
export PLEXSPACES_JWT_PRIVATE_KEY_FILE="${PLEXSPACES_JWT_PRIVATE_KEY_FILE:-$REPO_ROOT/certs/jwt-es256.pem}"

GREEN='\033[0;32m'
RED='\033[0;31m'
NC='\033[0m'
pass() { echo -e "${GREEN}PASS${NC} $1"; }
fail() { echo -e "${RED}FAIL${NC} $1" >&2; exit 1; }

strip_ansi() { sed 's/\x1b\[[0-9;]*m//g' "$1"; }

cleanup() { "$SCRIPT_DIR/multi_node_stop.sh" >/dev/null 2>&1 || true; }
trap cleanup EXIT

echo "== 1. start the cluster"
"$SCRIPT_DIR/multi_node_start.sh" >/dev/null || fail "cluster did not start (see $RUN_DIR/node*.log)"
pass "four nodes started one at a time"

echo "== 2. readiness"
for port in 8000 8001 8002 8003; do
  code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/ready")"
  [ "$code" = "200" ] || fail "port $port /ready answered $code"
done
pass "/ready is 200 on all four nodes"

echo "== 3. authentication and metrics"
eval "$("$REPO_ROOT/scripts/gen-test-jwt.sh")"
[ -n "${PLEXSPACES_TEST_TOKEN:-}" ] || fail "gen-test-jwt.sh did not set PLEXSPACES_TEST_TOKEN"
for port in 8000 8001 8002 8003; do
  code="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/api/v1/actors/genomics/qc_worker")"
  [ "$code" = "401" ] || fail "port $port answered $code to a request without a token (want 401)"
  code="$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $PLEXSPACES_TEST_TOKEN" "http://127.0.0.1:$port/metrics")"
  [ "$code" = "200" ] || fail "port $port /metrics with a token answered $code (want 200)"
done
pass "no token is 401, a valid token reads /metrics (200) on all four nodes"

echo "== 4. cluster membership"
strip_ansi "$RUN_DIR/node1.log" | grep -q "Connected to cluster_seed_nodes connected=3 failed=0" \
  || fail "node 1 did not connect to its three seed nodes (see $RUN_DIR/node1.log)"
pass "node 1 connected to all three seed nodes"

echo "== 5. worker pools per node"
# node: "<qc> <alignment> <chromosome> <annotation> <report>" from config/app-nodeN.toml
expected() {
  case "$1" in
    1) echo "0 0 0 0 0" ;;
    2) echo "2 2 0 0 0" ;;
    3) echo "0 0 24 0 0" ;;
    4) echo "0 0 0 1 1" ;;
  esac
}
for n in 1 2 3 4; do
  line="$(strip_ansi "$RUN_DIR/node$n.log" | grep "Starting genomics pipeline node" | head -1)"
  got="$(echo "$line" | sed -E 's/.*qc=([0-9]+) alignment=([0-9]+) chromosome=([0-9]+) annotation=([0-9]+) report=([0-9]+).*/\1 \2 \3 \4 \5/')"
  [ "$got" = "$(expected "$n")" ] || fail "node $n pools '$got', want '$(expected "$n")'"
done
pass "each node runs the pools of its app-nodeN.toml"

echo "== 6. graceful shutdown"
"$SCRIPT_DIR/multi_node_stop.sh" || fail "a node did not exit after SIGTERM"
trap - EXIT
for n in 1 2 3 4; do
  strip_ansi "$RUN_DIR/node$n.log" | grep -q "Node shutdown complete" \
    || fail "node $n did not log 'Node shutdown complete'"
  if strip_ansi "$RUN_DIR/node$n.log" | grep -q " ERROR "; then
    fail "node $n logged an ERROR line (see $RUN_DIR/node$n.log)"
  fi
done
pass "all four nodes shut down cleanly with no ERROR lines"

echo -e "${GREEN}All genomics multi-node checks passed${NC}"
