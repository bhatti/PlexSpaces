#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
#
# Stops the four genomics-pipeline nodes with SIGTERM, node 1 first (it dials the others), and
# waits for each to exit within its shutdown bound. A node that does not exit is reported and
# left running (never SIGKILLed): that is a shutdown bug to look at, not to hide.

set -uo pipefail

RUN_DIR="${GENOMICS_RUN_DIR:-/tmp/genomics-pipeline}"
EXIT_ATTEMPTS="${EXIT_ATTEMPTS:-250}"   # x 0.2 s = 50 s (global shutdown bound 30 s + margin)
status=0

for n in 1 2 3 4; do
  pid_file="$RUN_DIR/node$n.pid"
  [ -f "$pid_file" ] || continue
  pid="$(cat "$pid_file")"
  # A pid file can outlive its node; only signal a live process that is a genomics-node, never
  # an unrelated process that reused the pid.
  if kill -0 "$pid" 2>/dev/null && [ "$(ps -p "$pid" -o comm= 2>/dev/null | xargs basename 2>/dev/null)" = "genomics-node" ]; then
    echo "Stopping node $n (PID $pid) ..."
    kill -TERM "$pid"
    attempt=0
    while kill -0 "$pid" 2>/dev/null; do
      attempt=$((attempt + 1))
      if [ "$attempt" -ge "$EXIT_ATTEMPTS" ]; then
        echo "ERROR: node $n (PID $pid) did not exit after SIGTERM; see $RUN_DIR/node$n.log" >&2
        status=1
        break
      fi
      sleep 0.2
    done
  fi
  [ "$status" -eq 0 ] && rm -f "$pid_file"
done

exit "$status"
