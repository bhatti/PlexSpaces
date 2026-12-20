#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Compare an in-process `framework` run (bench.json) with the committed machine-class baseline.

Usage: check_baseline.py <run_dir> [baseline.json]   (default: baselines/<this machine class>.json)
Exit 1 when a metric is worse than the baseline by more than its tolerance. Memory is
deterministic (5 %); latency and throughput are noisy (25 %); compare only on the same machine class.
"""
import json
import os
import platform
import sys

HERE = os.path.dirname(os.path.abspath(__file__))


def machine_class():
    mem_gb = os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") // 2**30
    return f"{platform.system().lower()}-{platform.machine()}-{os.cpu_count()}c-{mem_gb}g"


def current(bench):
    levels = bench["footprint"]["levels"]
    last = levels[-1]
    one = next(r for r in bench["ask"]["runs"] if r["askers"] == 1)
    many = max(bench["tell"]["runs"], key=lambda r: r["senders"])
    return {
        "bytes_per_actor_50k": (last["bytes_per_actor"], "lower", 0.05),
        "bytes_per_queued_message": (bench["footprint"]["mailbox"]["bytes_per_queued_message"], "lower", 0.05),
        "in_process_ask_p50_us": (one["round_trip_latency"]["p50_us"], "lower", 0.25),
        "in_process_ask_p99_us": (one["round_trip_latency"]["p99_us"], "lower", 0.25),
        "tell_throughput_per_s": (many["per_sec"], "higher", 0.25),
        "spawn_rate_per_s": (last["spawn_per_sec"], "higher", 0.25),
    }


def main(argv):
    if not 2 <= len(argv) <= 3:
        print(__doc__)
        return 2
    with open(os.path.join(argv[1], "bench.json")) as f:
        bench = json.load(f)
    path = argv[2] if len(argv) == 3 else os.path.join(HERE, "..", "baselines", machine_class() + ".json")
    with open(path) as f:
        base = json.load(f)["metrics"]
    failed = 0
    for name, (now, better, tol) in current(bench).items():
        ref = base.get(name)
        if ref is None:
            print(f"SKIP  {name}: no baseline")
            continue
        change = (now - ref) / ref
        worse = change > tol if better == "lower" else change < -tol
        failed += worse
        print(f"{'FAIL' if worse else 'ok  '}  {name}: {now:.1f} vs baseline {ref} ({change:+.1%}, tolerance {tol:.0%}, {better} is better)")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
