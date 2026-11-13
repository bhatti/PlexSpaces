#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# Starts the four-node genomics-pipeline cluster with Docker Compose. The image is built from
# source by the multi-stage Dockerfile (any host; the first build is slow). `docker compose up
# --wait` returns once every service's /ready health check passes (node 1 starts after the
# others). The shared ES256 key defaults to <repo>/certs/jwt-es256.pem (override with
# GENOMICS_JWT_KEY_FILE) and must be readable by uid 1000 inside the container: on a Linux host
# whose user is not uid 1000, use a copy with mode 0644.
#
# Usage:  scripts/docker_up.sh

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
REPO_ROOT="$(cd "$PROJECT_DIR/../../../.." && pwd)"

if ! docker compose version >/dev/null 2>&1; then
  echo "ERROR: the 'docker compose' plugin was not found" >&2
  exit 1
fi
if ! docker info >/dev/null 2>&1; then
  echo "ERROR: the Docker daemon is not running" >&2
  exit 1
fi

KEY="${GENOMICS_JWT_KEY_FILE:-$REPO_ROOT/certs/jwt-es256.pem}"
[ -f "$KEY" ] || { echo "ERROR: $KEY does not exist" >&2; exit 1; }
export GENOMICS_JWT_KEY_FILE="$(cd "$(dirname "$KEY")" && pwd)/$(basename "$KEY")"

cd "$PROJECT_DIR"
docker compose up -d --build --wait
docker compose ps

echo
echo "Node endpoints (HTTP + gRPC on one port, published on localhost; authentication is on):"
echo "  coordinator   http://localhost:8000"
echo "  qc-alignment  http://localhost:8001"
echo "  chromosomes   http://localhost:8002"
echo "  annotation    http://localhost:8003"
echo "Logs: docker compose logs -f coordinator     Stop: scripts/docker_down.sh"
