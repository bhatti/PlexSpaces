#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Collects the numbers of several load-test runs into one markdown table.

Usage: summarize_matrix.py VUS LANG=RUN_DIR [LANG=RUN_DIR ...]

Each RUN_DIR is a `load-test-data/<run-id>` written by `load-test/k6/run.sh`; its `report.md`
holds a latency table and a resource-footprint table with one row per VU step. The summary
takes the row of the requested VU step for every language, so the languages are compared at the
same load. A missing run or step is shown as `n/a`, never as zero.
"""
import sys
from pathlib import Path


def table_rows(markdown, heading):
    """Rows (dict per header cell) of the first table under the `## heading` section."""
    lines = markdown.splitlines()
    start = next((i for i, line in enumerate(lines) if line.startswith("## " + heading)), None)
    if start is None:
        return []
    rows, header = [], None
    for line in lines[start + 1 :]:
        if line.startswith("## "):
            break
        if not line.startswith("|"):
            if header:
                break
            continue
        cells = [c.strip() for c in line.strip().strip("|").split("|")]
        if header is None:
            header = cells
        elif not set("".join(cells)) <= set("-: "):
            rows.append(dict(zip(header, cells)))
    return rows


def at_vus(rows, vus):
    return next((row for row in rows if row.get("VUs") == vus), {})


def summarize(vus, runs):
    out = [
        f"| language | req/s | p50 | p99 | RSS max | CPU per request |",
        "|---|---|---|---|---|---|",
    ]
    for lang, run_dir in runs:
        report = Path(run_dir) / "report.md"
        if not report.is_file():
            out.append(f"| {lang} | n/a | n/a | n/a | n/a | n/a |")
            continue
        text = report.read_text()
        latency = at_vus(table_rows(text, "Latency of one request"), vus)
        footprint = at_vus(table_rows(text, "Resource footprint"), vus)
        cell = lambda row, key: row.get(key, "n/a")
        out.append(
            f"| {lang} | {cell(latency, 'req/s')} | {cell(latency, 'p50')} | {cell(latency, 'p99')} "
            f"| {cell(footprint, 'RSS max')} | {cell(footprint, 'CPU per request')} |"
        )
    return "\n".join(out)


def main(argv):
    if len(argv) < 3:
        sys.exit(__doc__)
    runs = []
    for pair in argv[2:]:
        lang, _, run_dir = pair.partition("=")
        if not run_dir:
            sys.exit(f"expected LANG=RUN_DIR, got {pair!r}")
        runs.append((lang, run_dir))
    print(summarize(argv[1], runs))


if __name__ == "__main__":
    main(sys.argv)
