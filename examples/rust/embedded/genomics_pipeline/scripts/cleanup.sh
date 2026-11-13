#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# cleanup.sh - delete the local four-node cluster's run directory (databases, logs, pid files),
# optionally also the docker compose containers. Refuses to run while any node is alive.
#
# Usage:   ./scripts/cleanup.sh [--docker]
# Example: ./scripts/multi_node_stop.sh && ./scripts/cleanup.sh --docker
# Env:     GENOMICS_RUN_DIR  run directory to delete (default /tmp/genomics-pipeline)
# Asks for confirmation (y/N) before deleting anything. Never runs `cargo clean`: the example
# builds into the shared workspace target directory.

set -e

# Colors for output
GREEN='\033[0;32m'
BLUE='\033[0;34m'
YELLOW='\033[1;33m'
RED='\033[0;31m'
NC='\033[0m' # No Color

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"

echo -e "${BLUE}=== Genomics Pipeline Cleanup ===${NC}"
echo ""

cd "$PROJECT_DIR"

RUN_DIR="${GENOMICS_RUN_DIR:-/tmp/genomics-pipeline}"

# Refuse while ANY node is alive: deleting the run directory would orphan it.
for n in 1 2 3 4; do
    if [ -f "$RUN_DIR/node$n.pid" ] && kill -0 "$(cat "$RUN_DIR/node$n.pid")" 2>/dev/null; then
        echo -e "${RED}Error: node $n is still running${NC}"
        echo "Stop the cluster first:"
        echo "  ./scripts/multi_node_stop.sh   # For multi-node"
        echo "  ./scripts/docker_down.sh       # For Docker"
        exit 1
    fi
done

# Warn user
echo -e "${YELLOW}This will delete:${NC}"
echo "  - The local cluster run directory $RUN_DIR/ (node databases, logs, PID files)"
echo "  - Docker containers and network (if --docker flag used)"
echo ""
read -p "Continue? [y/N] " -n 1 -r
echo
if [[ ! $REPLY =~ ^[Yy]$ ]]; then
    echo -e "${BLUE}Cleanup cancelled${NC}"
    exit 0
fi

# Clean up local files
if [ -d "$RUN_DIR" ]; then
    echo -e "${BLUE}Removing the run directory...${NC}"
    rm -rf "$RUN_DIR"
    echo -e "${GREEN}  ✓ Run directory removed${NC}"
fi

# Clean up Docker containers if requested
if [ "${1:-}" == "--docker" ]; then
    if docker compose version &> /dev/null; then
        echo -e "${BLUE}Removing Docker containers...${NC}"
        docker compose down 2>/dev/null || true
        echo -e "${GREEN}  ✓ Docker containers removed${NC}"
    fi
fi

# Design decision: there is no `--all` / `cargo clean` any more. This example builds into the
# shared workspace target directory, so `cargo clean` here would delete the build of every
# example and the framework.

echo ""
echo -e "${GREEN}✅ Cleanup complete!${NC}"
echo ""
echo -e "${BLUE}Tip: Use --docker flag to also remove the Docker containers${NC}"
