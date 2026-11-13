#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# Starts the four genomics-pipeline nodes on this machine, one at a time. A node is started
# only after the previous one answers /ready, and node 1 (which dials the other three through
# its seed list) is started last. Authentication is on: every node uses the same ES256 key.
#
# Usage:  scripts/multi_node_start.sh            # build (release) and start
#         PROFILE=debug scripts/multi_node_start.sh
# Stop:   scripts/multi_node_stop.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
REPO_ROOT="$(cd "$PROJECT_DIR/../../../.." && pwd)"
PROFILE="${PROFILE:-release}"
RUN_DIR="${GENOMICS_RUN_DIR:-/tmp/genomics-pipeline}"
JWT_KEY="${PLEXSPACES_JWT_PRIVATE_KEY_FILE:-$REPO_ROOT/certs/jwt-es256.pem}"
READY_ATTEMPTS="${READY_ATTEMPTS:-150}"   # x 0.2 s = 30 s per node

# Each node gets its own base directory (databases, blobs, applications) under the run
# directory: the default, ~/plexspaces, would be shared by all four nodes.
# Node number, HTTP/gRPC port, role (start order: leaves first, the seed-dialling node 1 last).
NODES=("4:8003:annotation+report" "3:8002:chromosomes" "2:8001:qc+alignment" "1:8000:coordinator")

if [ ! -f "$JWT_KEY" ]; then
  echo "ERROR: the shared ES256 key $JWT_KEY does not exist (set PLEXSPACES_JWT_PRIVATE_KEY_FILE)" >&2
  exit 1
fi
# Each node runs from its own directory, so the key path must not be relative.
JWT_KEY="$(cd "$(dirname "$JWT_KEY")" && pwd)/$(basename "$JWT_KEY")"
if [ -f "$RUN_DIR/node1.pid" ] && kill -0 "$(cat "$RUN_DIR/node1.pid")" 2>/dev/null; then
  echo "ERROR: the cluster seems to be running; run scripts/multi_node_stop.sh first" >&2
  exit 1
fi

cd "$PROJECT_DIR"
if [ "$PROFILE" = "release" ]; then
  cargo build --release --bin genomics-node
else
  cargo build --bin genomics-node
fi
BIN="$REPO_ROOT/target/$PROFILE/genomics-node"
[ -x "$BIN" ] || { echo "ERROR: $BIN not found" >&2; exit 1; }

mkdir -p "$RUN_DIR"

# Ready = our node process is alive AND /ready answers. Checking the process first matters: a
# stale node already holding the port would otherwise make a node that died on bind look ready.
wait_ready() {
  local port="$1" pid="$2" attempt=0
  while kill -0 "$pid" 2>/dev/null; do
    if curl -fsS --max-time 2 -o /dev/null "http://127.0.0.1:$port/ready" 2>/dev/null \
      && kill -0 "$pid" 2>/dev/null; then
      return 0
    fi
    attempt=$((attempt + 1))
    [ "$attempt" -lt "$READY_ATTEMPTS" ] || return 1
    sleep 0.2
  done
  return 1   # the node died
}

for entry in "${NODES[@]}"; do
  IFS=: read -r n port role <<<"$entry"
  node_dir="$RUN_DIR/node$n"
  mkdir -p "$node_dir"
  echo "Starting node $n ($role) on 127.0.0.1:$port ..."
  (
    cd "$node_dir"
    PLEXSPACES_JWT_PRIVATE_KEY_FILE="$JWT_KEY" \
    PLEXSPACES_BASE_DIR="$node_dir/base" \
    APP_CONFIG_PATH="$PROJECT_DIR/config/app-node$n.toml" \
    RUST_LOG="${RUST_LOG:-info}" \
      exec "$BIN" --release-config "$PROJECT_DIR/config/node$n.yaml" \
      >"$RUN_DIR/node$n.log" 2>&1
  ) &
  echo $! >"$RUN_DIR/node$n.pid"
  if ! wait_ready "$port" "$(cat "$RUN_DIR/node$n.pid")"; then
    echo "ERROR: node $n did not become ready; last log lines:" >&2
    tail -n 20 "$RUN_DIR/node$n.log" >&2 || true
    "$SCRIPT_DIR/multi_node_stop.sh" || true
    exit 1
  fi
  echo "  node $n ready (PID $(cat "$RUN_DIR/node$n.pid"))"
done

echo
echo "Cluster is running. Logs: $RUN_DIR/node*.log   Stop: scripts/multi_node_stop.sh"
echo "  node 1 coordinator        http://127.0.0.1:8000"
echo "  node 2 qc + alignment     http://127.0.0.1:8001"
echo "  node 3 chromosomes (24)   http://127.0.0.1:8002"
echo "  node 4 annotation+report  http://127.0.0.1:8003"
