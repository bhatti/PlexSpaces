#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Run a command and kill its whole process tree when the tree's combined RSS passes a limit.
# Covers ad-hoc runs (cargo-mutants, bench binaries) that collect.sh does not watch.
# Usage: guard.sh <limit_mb> <command> [args...]      exit 137 = killed for memory
set -u
[ $# -ge 2 ] && [[ "$1" =~ ^[0-9]+$ ]] || { echo "usage: guard.sh <limit_mb> <command> [args...]" >&2; exit 2; }
LIMIT_MB="$1"; shift
descendants() { local p; for p in $(pgrep -P "$1" 2>/dev/null); do echo "$p"; descendants "$p"; done; }
tree_rss_mb() {
  local kb=0 p r
  for p in "$1" $(descendants "$1"); do
    r=$(ps -o rss= -p "$p" 2>/dev/null | tr -d ' '); kb=$(( kb + ${r:-0} ))
  done
  echo $(( kb / 1024 ))
}
# Descendants first, then the root, all SIGKILL.
kill_tree() { local p; for p in $(descendants "$CMD" | sort -rn) "$CMD"; do kill -9 "$p" 2>/dev/null; done; }
"$@" &
CMD=$!
trap 'kill_tree; exit 143' INT TERM
while kill -0 "$CMD" 2>/dev/null; do
  RSS=$(tree_rss_mb "$CMD")
  if [ "$RSS" -ge "$LIMIT_MB" ]; then
    echo "guard.sh: tree RSS ${RSS}MB >= ${LIMIT_MB}MB, killing: $*" >&2
    kill_tree
    wait "$CMD" 2>/dev/null; exit 137
  fi
  sleep 1
done
wait "$CMD"
