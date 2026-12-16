# SPDX-License-Identifier: AGPL-3.0-or-later
"""Writes the readable report of one load-test run.

Usage: python3 -I report.py <run-dir>      writes <run-dir>/report.html (the dashboard), report.md and
                                           report.txt (the same numbers as text)

A run made with `run.sh --repeat N` holds `rep-1 .. rep-N`, each a run directory of its own (run
this script on each for its detailed report); on the parent it writes the spread of every metric
across the repetitions instead (median, min, max, IQR, `noisy`).

Reads what `run.sh` left in the run directory: `scenario.json` (what was run),
`lang-*/<label>.result.json` (one per k6 echo run: latency percentiles in microseconds, split
into compute and coordination), `metrics.csv` (RSS and CPU of the servers, per language directory or in the run directory),
`bench.txt` (in-process framework benchmark) and the capacity logs.
"""
import math
import csv
import glob
import importlib.util
import json
import os
import re
import sys
from datetime import datetime, timedelta, timezone


def load_json(path):
    with open(path) as f:
        return json.load(f)


def us(value):
    """A microsecond value as the unit a reader expects."""
    if value is None:
        return "n/a"
    if value < 1000:
        return f"{value:.0f}µs" if value >= 10 else f"{value:.1f}µs"
    if value < 1_000_000:
        return f"{value / 1000:.2f}ms"
    return f"{value / 1_000_000:.2f}s"


def pct(part, whole):
    return "n/a" if not whole else f"{100 * part / whole:.0f}%"


def table(header, rows):
    widths = [max(len(str(r[i])) for r in [header] + rows) for i in range(len(header))]
    line = lambda r: "| " + " | ".join(str(c).ljust(w) for c, w in zip(r, widths)) + " |"
    return "\n".join([line(header), "|" + "|".join("-" * (w + 2) for w in widths) + "|"] + [line(r) for r in rows])


def run_key(r):
    return [r["actor_type"], r["op"], r["work"], r["vus"]]


def echo_results(run_dir, scenario):
    """The k6 results in the order the scenario lists its actor kinds, then by handler work."""
    results = []
    for path in sorted(glob.glob(os.path.join(run_dir, "lang-*", "*.result.json"))):
        result = load_json(path)
        result["label"] = os.path.basename(path).removesuffix(".result.json")
        results.append(result)
    kinds = scenario["params"]["actor"].split(",")
    return sorted(results, key=lambda r: (kinds.index(r["actor_type"]), r["op"], r["work"], r["vus"]))


def accepted_rps(r):
    return r["rps"] * (1 - r.get("rejected_rate", 0))


def latency_section(results):
    header = ["actor", "op", "work", "VUs", "req/s", "p50", "p90", "p95", "p99", "p99.9", "max", "rejected", "errors"]
    rows = []
    for r in results:
        lat = r["latency_us"] or {}
        rows.append([
            r["actor_type"], r["op"], r["work"], r["vus"], f"{accepted_rps(r):.0f}",
            us(lat.get("p50")), us(lat.get("p90")), us(lat.get("p95")), us(lat.get("p99")),
            us(lat.get("p999")), us(lat.get("max")), f"{r.get('rejected_rate', 0) * 100:.1f}%",
            f"{r['actor_error_rate'] * 100:.2f}%",
        ])
    return (
        "## Latency of one request\n\n"
        "Time from sending the HTTP request to receiving the reply, measured by k6 with "
        "sub-millisecond resolution. For `tell` the reply only confirms the message was "
        "queued; for `ask` it includes the actor running the handler. The load is closed-loop "
        "(each VU sends its next request when the reply arrives), so once the server is "
        "saturated latency is about VUs / req/s (Little's law): run with fewer VUs to see "
        "latency without queueing. `rejected` is the share of requests the server refused with "
        "HTTP 429 because the actor's mailbox was full (backpressure); they are left out of the "
        "latency figures and of `req/s`, which counts accepted requests only.\n\n" + table(header, rows)
    )


def unloaded_section(every):
    """The one-client reference runs: the latency of a request with nothing queued."""
    rows = [[r["actor_type"], r["op"], us(r["latency_us"]["p50"]), us(r["latency_us"]["p99"])]
            for r in every if r.get("calibration") and r.get("latency_us")]
    if not rows:
        return ""
    return ("## Unloaded latency (one client)\n\nThe latency of a request with nothing queued behind it: the floor "
            "under the loaded numbers above.\n\n" + table(["actor", "op", "p50", "p99"], rows))


def split_section(results):
    header = ["actor", "op", "work", "VUs", "compute p50", "compute p99", "coordination p50",
              "coordination p99", "compute share", "coordination share"]
    rows, any_split = [], False
    for r in results:
        comp, coord = r.get("compute_us"), r.get("coordination_us")
        if not comp or not coord:
            rows.append(run_key(r) + ["n/a"] * 6)
            continue
        any_split = True
        total = comp["avg"] + coord["avg"]
        rows.append(run_key(r) + [
            us(comp["p50"]), us(comp["p99"]),
            us(coord["p50"]), us(coord["p99"]), pct(comp["avg"], total), pct(coord["avg"], total),
        ])
    note = (
        "**Compute** is the time the actor spent inside its handler (it reports this itself; "
        "`work` is how many loop iterations the handler spins, to model real computation). "
        "**Coordination** is everything else in the round trip: HTTP, routing, mailbox "
        "hand-over, scheduling and the reply. Shares use the mean of each. A `tell` reply does "
        "not carry handler time, so only `ask` runs are split."
    )
    if not any_split:
        note += " (No run here reported handler time.)"
    return "## Computation versus coordination\n\n" + note + "\n\n" + table(header, rows)


def metrics_paths(run_dir):
    """metrics.csv of every language directory, or the run directory's own (manual servers,
    in-process benchmarks)."""
    return sorted(glob.glob(os.path.join(run_dir, "lang-*", "metrics.csv"))
                  + glob.glob(os.path.join(run_dir, "metrics.csv")))


def read_metrics(run_dir):
    """RSS and CPU samples of every server: (timestamp, rss_mb, cpu_pct) per sample."""
    samples = []
    for path in sorted(metrics_paths(run_dir)):
        with open(path) as f:
            for row in csv.DictReader(f):
                try:
                    stamp = datetime.strptime(row["timestamp"], "%Y-%m-%dT%H:%M:%SZ")
                    rss = float(row["embedded_rss_mb"] or 0) + float(row["main_rss_mb"] or 0)
                    cpu = float(row["embedded_cpu_pct"] or 0) + float(row["main_cpu_pct"] or 0)
                except (KeyError, ValueError):
                    continue
                samples.append((stamp, rss, cpu))
    return samples


def run_resources(r, samples):
    """RSS and CPU of the server during one k6 run, from its own time window in metrics.csv;
    None when the window holds fewer than two samples."""
    start = datetime.fromtimestamp(r["started_at_epoch_s"], tz=timezone.utc).replace(tzinfo=None)
    active = r.get("active_s", r["duration_s"])
    end = start + timedelta(seconds=active)
    window = [s for s in samples if start <= s[0] <= end]
    if len(window) < 2:
        return None
    rss = [s[1] for s in window]
    cpu = [s[2] for s in window]
    # CPU seconds = sum of (cpu% over one interval) x interval length.
    cpu_seconds = sum(
        window[i][2] / 100 * (window[i][0] - window[i - 1][0]).total_seconds()
        for i in range(1, len(window))
    )
    span = (window[-1][0] - window[0][0]).total_seconds() or 1
    requests = r["requests"] * span / active
    if requests <= 0:
        return None
    return {
        "rss_max": max(rss), "rss_growth": max(rss) - min(rss),
        "cpu_mean": sum(cpu) / len(cpu), "cpu_peak": max(cpu),
        "cpu_us_per_request": cpu_seconds * 1e6 / requests,
    }


def resource_section(run_dir, results):
    """Server RSS and CPU during each k6 run (its own time window in metrics.csv)."""
    samples = read_metrics(run_dir)
    if not samples or not results:
        return ""
    rows = []
    for r in results:
        res = run_resources(r, samples)
        if res is None:
            rows.append(run_key(r) + ["n/a"] * 4)
            continue
        rows.append(run_key(r) + [
            f"{res['rss_max']:.0f} MB", f"{res['rss_growth']:+.0f} MB",
            f"{res['cpu_mean']:.0f}% / {res['cpu_peak']:.0f}%", us(res["cpu_us_per_request"]),
        ])
    return (
        "## Resource footprint\n\n"
        "Server process only (the load generator is not included), sampled every few seconds "
        "during each run. 100% CPU is one core. Memory growth during a run is state the actors "
        "keep (for example a journal) or buffers; CPU per request is the server's CPU time "
        "divided by all requests it received, including rejected ones.\n\n"
        + table(["actor", "op", "work", "VUs", "RSS max", "RSS growth", "CPU mean / peak", "CPU per request"], rows)
    )


def bench_section(run_dir):
    path = os.path.join(run_dir, "bench.txt")
    if not os.path.exists(path):
        return ""
    with open(path) as f:
        text = "".join(line for line in f if not line.startswith("outbox section:") and not line.startswith("JSON:"))
    return (
        "## Cost of an actor and of the mailbox (in-process, no HTTP)\n\n"
        "Measured inside one process, so these numbers are the framework itself. `bytes per "
        "actor` is memory per idle actor; `tell` is the cost to enqueue; `ask` is a full "
        "round trip; `idempotency` is the price of deduplication; `outbox` compares durable "
        "database-backed delivery with a direct tell.\n\n```\n" + text.strip() + "\n```"
    )


def other_results_section(run_dir):
    """The summary box of every k6/Node run that writes no result file (kv, spawn, websockets,
    capacity): shown as the scenario printed it."""
    blocks = []
    for path in sorted(glob.glob(os.path.join(run_dir, "lang-*", "*.log"))):
        name = os.path.basename(path)
        if name == "server.log" or os.path.exists(path[:-4] + ".result.json"):
            continue
        with open(path, errors="replace") as f:
            box = [l for l in f.read().splitlines() if l.startswith(("║", "╔", "╠", "╚"))]
        if box:
            blocks.append(f"### {name[:-4]}\n\n```\n" + "\n".join(box[-30:]) + "\n```")
    return "## Results\n\n" + "\n\n".join(blocks) if blocks else ""


def whole_run_resource_section(run_dir):
    """RSS and CPU over the whole run, for scenarios that write no per-run result file."""
    samples = read_metrics(run_dir)
    if not samples:
        return ""
    rss = [s[1] for s in samples]
    cpu = [s[2] for s in samples]
    # In-process runs (actor_bench) have no monitored server: all-zero samples mean "not measured".
    rss_cell = (f"{min(rss):.0f} / {max(rss):.0f} / {max(rss) - min(rss):.0f} MB"
                if max(rss) > 0 else "n/a (in-process run; see the bench report)")
    rows = [
        ["server RSS (min / max / growth)", rss_cell],
        ["CPU (mean / peak)", f"{sum(cpu) / len(cpu):.0f}% / {max(cpu):.0f}%"],
    ]
    return "## Resource footprint\n\nWhole run, server process only.\n\n" + table(["measure", "value"], rows)


def server_log_section(run_dir):
    lines = []
    for path in sorted(glob.glob(os.path.join(run_dir, "lang-*", "server.log"))):
        with open(path, errors="replace") as f:
            text = f.read()
        errors = len(re.findall(r"\bERROR\b", text))
        warns = len(re.findall(r"\bWARN\b", text))
        size = len(text.splitlines())
        lines.append(f"- `{os.path.relpath(path, run_dir)}`: {size} lines, {errors} errors, {warns} warnings"
                     + ("; the server wrote nothing (it logs only on errors)" if size == 0 else ""))
        shown = [l for l in text.splitlines() if re.search(r"\b(ERROR|WARN)\b", l)][-30:]
        lines += [f"    {l[:300]}" for l in shown]
    return "## Server log\n\n" + "\n".join(lines) if lines else ""


# ─── HTML dashboard ──────────────────────────────────────────────────────────
# One self-contained file (inline SVG, no scripts, no network) so it opens anywhere and can be
# archived with the run. Layout: dark navigation on the left, KPI tiles, then cards.

PALETTE = ["#2f6fed", "#e5484d", "#18a572", "#f5a524", "#8e4ec6", "#12a5bd", "#d6409f", "#6b7280"]
# Design goal for the idle footprint of one actor (bytes), drawn on the footprint chart.
FOOTPRINT_TARGET_BYTES = 512
STAGES = ["handler", "framework (dispatch + routing)", "HTTP floor", "queueing"]
STAGE_COLORS = {"handler": "#18a572", "framework (dispatch + routing)": "#2f6fed",
                "HTTP floor": "#f5a524", "queueing": "#e5484d", "HTTP and queueing": "#f5a524"}


def esc(text):
    return str(text).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def nice_max(value):
    """The next round number at or above value, for an axis end."""
    if value <= 0:
        return 1.0
    mag = 10 ** math.floor(math.log10(value))
    for step in (1, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10):
        if step * mag >= value:
            return step * mag
    return 10 * mag


def fmt_axis(v):
    if abs(v) >= 1e6:
        return f"{v / 1e6:g}M"
    if abs(v) >= 1e3:
        return f"{v / 1e3:g}k"
    return f"{v:g}"


def line_chart(title, series, xlabel, ylabel, logx=False, hline=None, bands=None, width=560, height=280):
    """series: {name: [(x, y), ...]}; hline: (y, label); bands: [(x0, x1, label)] shaded spans."""
    pts = [p for ps in series.values() for p in ps]
    if not pts:
        return ""
    left, right, top, bottom = 56, 14, 16, 46
    pw, ph = width - left - right, height - top - bottom
    xs = [p[0] for p in pts]
    ymax = nice_max(max([p[1] for p in pts] + ([hline[0]] if hline else [])))
    tx = (lambda x: math.log10(max(x, 1e-9))) if logx else (lambda x: x)
    lo, hi = tx(min(xs)), tx(max(xs))
    sx = lambda x: left + (pw / 2 if hi == lo else (tx(x) - lo) / (hi - lo) * pw)
    sy = lambda y: top + ph - y / ymax * ph
    out = [f'<svg viewBox="0 0 {width} {height}" role="img" aria-label="{esc(title)}">']
    for i in range(5):
        y = ymax * i / 4
        out.append(f'<line x1="{left}" x2="{left + pw}" y1="{sy(y):.1f}" y2="{sy(y):.1f}" class="grid"/>')
        out.append(f'<text x="{left - 6}" y="{sy(y) + 3.5:.1f}" class="ax" text-anchor="end">{fmt_axis(y)}</text>')
    for j, (x0, x1, label) in enumerate(bands or []):
        out.append(f'<rect x="{sx(x0):.1f}" y="{top}" width="{max(sx(x1) - sx(x0), 1):.1f}" height="{ph}" class="band{j % 2}"><title>{esc(label)}</title></rect>')
    if logx or len(set(xs)) <= 12:
        ticks = sorted(set(xs))
    else:
        ticks = [min(xs) + (max(xs) - min(xs)) * i / 5 for i in range(6)]
    for x in ticks:
        out.append(f'<text x="{sx(x):.1f}" y="{top + ph + 14}" class="ax" text-anchor="middle">{fmt_axis(round(x, 1))}</text>')
    out.append(f'<text x="{left + pw / 2}" y="{height - 6}" class="al" text-anchor="middle">{esc(xlabel)}</text>')
    out.append(f'<text x="12" y="{top + ph / 2}" class="al" text-anchor="middle" transform="rotate(-90 12 {top + ph / 2})">{esc(ylabel)}</text>')
    if hline:
        out.append(f'<line x1="{left}" x2="{left + pw}" y1="{sy(hline[0]):.1f}" y2="{sy(hline[0]):.1f}" class="ref"/>')
        out.append(f'<text x="{left + pw}" y="{sy(hline[0]) - 4:.1f}" class="ax" text-anchor="end">{esc(hline[1])}</text>')
    many = len(pts) > 60
    for i, (name, ps) in enumerate(series.items()):
        color = PALETTE[i % len(PALETTE)]
        ps = sorted(ps)
        d = " ".join(f"{sx(x):.1f},{sy(y):.1f}" for x, y in ps)
        if len(ps) > 1:
            out.append(f'<polyline points="{d}" fill="none" stroke="{color}" stroke-width="1.8" stroke-linejoin="round"/>')
        if not many:
            for x, y in ps:
                out.append(f'<circle cx="{sx(x):.1f}" cy="{sy(y):.1f}" r="3.2" fill="{color}"><title>{esc(name)}: {fmt_axis(x)} → {y:.4g}</title></circle>')
    out.append("</svg>")
    return card(title, "".join(out) + legend(list(series)))


def hbar_chart(title, rows, fmt, color=PALETTE[0], width=560):
    """rows: [(label, value)]; one horizontal bar each (like the reference's 'by instance')."""
    rows = [(l, v) for l, v in rows if v is not None]
    if not rows:
        return ""
    lw, bh, gap = 170, 18, 9
    height = 12 + len(rows) * (bh + gap) + 8
    top_value = max(v for _, v in rows) or 1
    scale = (width - lw - 90) / top_value
    out = [f'<svg viewBox="0 0 {width} {height}" role="img" aria-label="{esc(title)}">']
    for i, (label, v) in enumerate(rows):
        y = 8 + i * (bh + gap)
        out.append(f'<text x="{lw - 8}" y="{y + 13}" class="ax" text-anchor="end">{esc(label)}</text>')
        out.append(f'<rect x="{lw}" y="{y}" width="{max(v * scale, 1):.1f}" height="{bh}" rx="2" fill="{color}"/>')
        out.append(f'<text x="{lw + v * scale + 6:.1f}" y="{y + 13}" class="ax">{esc(fmt(v))}</text>')
    out.append("</svg>")
    return card(title, "".join(out))


def stacked_bars(title, rows, parts, width=900):
    """rows: [(label, {part: µs})]; one stacked horizontal bar per row."""
    rows = [(label, v) for label, v in rows if sum(v.get(p, 0) for p in parts) > 0]
    if not rows:
        return ""
    lw, bh, gap = 190, 24, 10
    height = 12 + len(rows) * (bh + gap)
    top_total = max(sum(v.get(p, 0) for p in parts) for _, v in rows)
    scale = (width - lw - 90) / top_total
    out = [f'<svg viewBox="0 0 {width} {height}" role="img" aria-label="{esc(title)}">']
    for r, (label, vals) in enumerate(rows):
        y = 8 + r * (bh + gap)
        out.append(f'<text x="{lw - 8}" y="{y + 16}" class="ax" text-anchor="end">{esc(label)}</text>')
        x = lw
        for part in parts:
            w = vals.get(part, 0) * scale
            if w > 0:
                out.append(f'<rect x="{x:.1f}" y="{y}" width="{w:.1f}" height="{bh}" fill="{STAGE_COLORS[part]}"><title>{esc(part)}: {us(vals[part])}</title></rect>')
            x += w
        out.append(f'<text x="{x + 6:.1f}" y="{y + 16}" class="ax">{us(sum(vals.get(p, 0) for p in parts))}</text>')
    out.append("</svg>")
    items = "".join(f'<span><i style="background:{STAGE_COLORS[p]}"></i>{esc(p)}</span>' for p in parts)
    return card(title, "".join(out) + f'<div class="legend">{items}</div>', wide=True)


def legend(names):
    if len(names) < 2:
        return ""
    items = "".join(f'<span><i style="background:{PALETTE[i % len(PALETTE)]}"></i>{esc(n)}</span>' for i, n in enumerate(names))
    return f'<div class="legend">{items}</div>'


def card(title, body, wide=False, note=""):
    extra = f'<p class="note">{note}</p>' if note else ""
    return f'<section class="card{" wide" if wide else ""}"><h3>{esc(title)}</h3>{extra}{body}</section>'


def kpi(label, value, unit, sub, tone=""):
    return (f'<div class="tile {tone}"><div class="tl">{esc(label)}</div>'
            f'<div class="tv">{esc(value)}<small>{esc(unit)}</small></div><div class="ts">{esc(sub)}</div></div>')


def html_table(header, rows):
    head = "".join(f"<th>{esc(h)}</th>" for h in header)
    body = "".join("<tr>" + "".join(f"<td>{esc(c)}</td>" for c in r) + "</tr>" for r in rows)
    return f'<div class="scroll"><table><tr>{head}</tr>{body}</table></div>'


def split_value(text):
    """'1.12ms' -> ('1.12', 'ms'): the number and unit of a formatted duration."""
    m = re.match(r"([0-9.]+)(\D+)$", text)
    return (m.group(1), m.group(2)) if m else (text, "")


# ── data ──

def snapshot_quantile(snapshot, name, quantile):
    table = (snapshot or {}).get("embedded_metrics_table") or {}
    vals = [m["value"] for m in table.get("metrics", [])
            if m["name"] == name and m["labels"].get("quantile") == quantile
            and m["labels"].get("namespace") not in ("__other__", "")]
    vals = [v for v in vals if v > 0]
    return max(vals) if vals else None


def snapshot_total(snapshot, name, **labels):
    table = (snapshot or {}).get("embedded_metrics_table") or {}
    return sum(m["value"] for m in table.get("metrics", [])
               if m["name"] == name and all(m["labels"].get(k) == v for k, v in labels.items()))


def load_snapshot(run_dir, label):
    paths = sorted(glob.glob(os.path.join(run_dir, "lang-*", "snapshots", f"snap_{label}_2*.json")))
    return load_json(paths[-1]) if paths else None


def run_name(r):
    return f"{r['actor_type']} · {r['vus']} VUs" + (f" · work {r['work']}" if r["work"] else "")


def unloaded_p50(calibrations, r):
    c = calibrations.get((r["actor_type"], r["op"]))
    return c["latency_us"]["p50"] if c and c.get("latency_us") else None


def breakdown_rows(run_dir, results, calibrations):
    """Where the median round trip of each ask or tell run goes (a tell has no handler time).

    handler       the actor's own code (reported by the actor)
    framework     the node's own timers: mailbox hand-over, scheduling, routing
    HTTP floor    the unloaded (1 client) latency minus handler and framework: HTTP, JSON, socket
    queueing      the median under load minus the unloaded latency: waiting behind other requests
    Without an unloaded run, HTTP floor and queueing cannot be told apart and are shown together.
    """
    rows = []
    for r in results:
        if not r.get("latency_us"):
            continue
        snap = load_snapshot(run_dir, r["label"])
        proc = (snapshot_quantile(snap, "plexspaces_actor_message_processing_duration_seconds", "0.5") or 0) * 1e6
        route = (snapshot_quantile(snap, "plexspaces_actor_message_routing_duration_seconds", "0.5") or 0) * 1e6
        handler = (r.get("compute_us") or {}).get("p50", 0)
        framework = max(0.0, proc - handler) + route
        total = r["latency_us"]["p50"]
        floor = unloaded_p50(calibrations, r)
        if floor is None:
            rows.append((run_name(r), {"handler": handler, "framework (dispatch + routing)": framework,
                                       "HTTP and queueing": max(0.0, total - handler - framework)}))
        else:
            floor = min(floor, total)
            rows.append((run_name(r), {"handler": handler, "framework (dispatch + routing)": framework,
                                       "HTTP floor": max(0.0, floor - handler - framework),
                                       "queueing": max(0.0, total - floor)}))
    return rows


def sweep_groups(results):
    groups = {}
    for r in results:
        groups.setdefault((r["actor_type"], r["op"], r["work"]), []).append(r)
    return {k: sorted(v, key=lambda r: r["vus"]) for k, v in groups.items() if len(v) > 1}


def knee(runs):
    """The VU count after which more load adds under 5% throughput: the saturation point."""
    for prev, cur in zip(runs, runs[1:]):
        if accepted_rps(cur) < accepted_rps(prev) * 1.05:
            return prev["vus"]
    return None


def csv_series(run_dir):
    """Every column of metrics.csv as lists, with seconds since the first sample."""
    rows = []
    for path in sorted(metrics_paths(run_dir)):
        with open(path) as f:
            rows += list(csv.DictReader(f))
    out = []
    for row in rows:
        try:
            out.append((datetime.strptime(row["timestamp"], "%Y-%m-%dT%H:%M:%SZ"), row))
        except (KeyError, ValueError):
            continue
    return sorted(out, key=lambda x: x[0])


def num(row, key):
    try:
        return float(row.get(key) or 0)
    except ValueError:
        return 0.0


def run_bands(results, t0):
    bands = []
    for r in results:
        start = (datetime.fromtimestamp(r["started_at_epoch_s"], tz=timezone.utc).replace(tzinfo=None) - t0).total_seconds()
        bands.append((start, start + r["duration_s"], run_name(r)))
    return bands


def timeseries_cards(run_dir, results):
    data = csv_series(run_dir)
    if len(data) < 2:
        return []
    t0 = data[0][0]
    secs = lambda d: (d[0] - t0).total_seconds()
    bands = run_bands(results, t0) if results else None
    cards = [
        line_chart("Server CPU (100% = one core)", {"CPU %": [(secs(d), num(d[1], "embedded_cpu_pct") + num(d[1], "main_cpu_pct")) for d in data]}, "seconds", "CPU %", bands=bands),
        line_chart("Server memory", {"RSS MB": [(secs(d), num(d[1], "embedded_rss_mb") + num(d[1], "main_rss_mb")) for d in data]}, "seconds", "MB", bands=bands),
        line_chart("Live actors", {"actors": [(secs(d), num(d[1], "embedded_actors") + num(d[1], "main_actors")) for d in data]}, "seconds", "actors", bands=bands),
    ]
    if "msgs_processed_total" in data[0][1]:
        rate = lambda key: [(secs(b), max(0.0, num(b[1], key) - num(a[1], key)) / max(secs(b) - secs(a), 1e-9))
                            for a, b in zip(data, data[1:])]
        cards += [
            line_chart("Messages processed per second (server counter)", {"messages/s": rate("msgs_processed_total")}, "seconds", "messages/s", bands=bands),
            line_chart("Messages per second per live actor", {"messages/s per actor": [
                (secs(b), max(0.0, num(b[1], "msgs_processed_total") - num(a[1], "msgs_processed_total")) / max(secs(b) - secs(a), 1e-9)
                 / max(num(b[1], "embedded_actors") + num(b[1], "main_actors"), 1.0)) for a, b in zip(data, data[1:])]},
                       "seconds", "messages/s per actor", bands=bands),
            line_chart("Mailbox enqueues per second", {"accepted": rate("mailbox_accepted_total"), "rejected (full)": rate("mailbox_rejected_total")}, "seconds", "per second", bands=bands),
            line_chart("Asks in flight (server counter)", {"in flight": [(secs(d), num(d[1], "pending_asks")) for d in data]}, "seconds", "requests", bands=bands),
            line_chart("Server-side timers (median)", {"processing": [(secs(d), num(d[1], "srv_processing_p50_us")) for d in data],
                                                        "routing": [(secs(d), num(d[1], "srv_routing_p50_us")) for d in data]}, "seconds", "µs", bands=bands),
        ]
    return cards


def footprint_cards(run_dir):
    path = os.path.join(run_dir, "bench.json")
    if not os.path.exists(path):
        return [], ""
    fp = load_json(path).get("footprint")
    if not fp or not fp.get("levels"):
        return [], ""
    levels = [l for l in fp["levels"] if l.get("added", 1) > 0]
    if not levels:
        return [], ""
    ask = [l for l in levels if l.get("ask_latency", {}).get("count")]
    last = levels[-1]
    note = (f"At the measured {last['bytes_per_actor'] / 1024:.1f} KB per actor, one million actors need about "
            f"{last['bytes_per_actor'] * 1e6 / 1e9:.1f} GB; the design target of {FOOTPRINT_TARGET_BYTES} bytes "
            f"needs {FOOTPRINT_TARGET_BYTES * 1e6 / 1e9:.1f} GB.")
    if last.get("stopped_at_memory_limit"):
        note += (f" The sweep stopped at {last['actors']:,} actors because the memory budget was reached "
                 "(a limit of this machine and budget, not a crash).")
    rows = [[f"{l['actors']:,}", f"{l['rss_mb']:.0f} MB", f"{l['bytes_per_actor']:.0f}", f"{l['spawn_per_sec']:.0f}",
             us(l["spawn_latency"].get("p50_us")), us(l.get("ask_latency", {}).get("p50_us")),
             us(l.get("ask_latency", {}).get("p99_us"))] for l in levels]
    cards = [
        line_chart("Memory per idle actor", {"bytes per actor": [(l["actors"], l["bytes_per_actor"]) for l in levels]},
                   "actors alive", "bytes", logx=True, hline=(FOOTPRINT_TARGET_BYTES, f"target {FOOTPRINT_TARGET_BYTES} B")),
        line_chart("Ask latency as actor count grows", {"p50": [(l["actors"], l["ask_latency"]["p50_us"]) for l in ask],
                                                          "p99": [(l["actors"], l["ask_latency"]["p99_us"]) for l in ask]}, "actors alive", "µs", logx=True),
        line_chart("Spawn rate", {"actors/s": [(l["actors"], l["spawn_per_sec"]) for l in levels]}, "actors alive", "per second", logx=True),
        card("Footprint by level", html_table(["actors", "RSS", "bytes/actor", "spawn/s", "spawn p50", "ask p50", "ask p99"], rows), wide=True),
    ]
    mb = fp.get("mailbox")
    if mb:
        idle_b, queued_b = mb["bytes_per_idle_mailbox"], mb["bytes_per_queued_message"]
        share = pct(idle_b, last["bytes_per_actor"]) if last["bytes_per_actor"] else "n/a"
        tiles = [kpi("Per actor (idle)", f"{last['bytes_per_actor']:,.0f}", "B", f"at {last['actors']:,} actors, includes its mailbox"),
                 kpi("Per idle mailbox", f"{idle_b:,.0f}", "B", f"capacity {mb['default_capacity']:,}; {share} of an actor"),
                 kpi("Per queued message", f"{queued_b:,.0f}", "B", "16-byte payload waiting in a mailbox"),
                 kpi("Actor without mailbox", f"{max(0.0, last['bytes_per_actor'] - idle_b):,.0f}", "B", "task, registry entry, state")]
        cards.insert(0, f'<div class="tiles" style="grid-column:1/-1">{"".join(tiles)}</div>')
        note += (f" An idle mailbox costs {idle_b:,.0f} B and each queued message {queued_b:,.0f} B, so a full mailbox of "
                 f"{mb['default_capacity']:,} messages adds about {queued_b * mb['default_capacity'] / 1024:,.0f} KB to its actor.")
    return cards, note


KIND_TEXT = {
    "regular": "regular in-memory actor, spawned before the run",
    "virtual": "virtual actor, activated on first message and deactivated when idle",
    "durable": "durable actor, state journaled to the database",
    "durable-mailbox": "durable actor with a database-backed mailbox",
    "idempotent": "regular actor with mailbox idempotency (deduplication) turned on",
}
OP_TEXT = {"ask": "ask (request and reply: the client waits for the actor's answer)",
           "tell": "tell (fire and forget: the client waits only until the message is enqueued)"}


def setup_card(scenario, results):
    """What is being tested and with which configuration, from scenario.json."""
    p, st = scenario["params"], scenario.get("setup", {})
    rows = [["scenario", f"{scenario['scenario']}: {scenario['description']}"],
            ["target", f"{scenario['lang']} (the actor server under test, driven over HTTP by k6)"]]
    if p.get("op"):
        rows.append(["operation", OP_TEXT.get(p["op"], p["op"])])
    if p.get("actor"):
        rows.append(["actor kind", "; ".join(f"{k}: {KIND_TEXT.get(k, k)}" for k in p["actor"].split(","))])
    if p.get("vus"):
        rows.append(["concurrent clients (VUs)", f"{p['vus']} (closed loop: each sends its next request when the reply arrives)"])
    if p.get("duration"):
        rows.append(["duration per run", p["duration"]])
    if p.get("work") not in (None, ""):
        rows.append(["handler work (loop iterations)", p["work"]])
    if st.get("warm_count"):
        rows.append(["pre-spawned actors", f"{st['warm_count']} per actor kind (--warm-count); the server also hosts the other kinds, so it shows more live actors"])
    if st.get("cpus"):
        rows.append(["CPU budget", f"{st['cpus']} cores: server {st.get('server_threads', '?')} worker threads, load generator {st.get('k6_threads', '?')}"])
    rows.append(["memory budget", f"{p.get('mem_limit_mb', '?')} MB for server + load generator (run is killed above it)"])
    if st.get("auth"):
        rows.append(["authentication", st["auth"]])
    if st.get("host"):
        rows.append(["machine", st["host"]])
    return card("What is being tested", html_table(["setting", "value"], rows).replace("<table", "<table class=\"kv\"", 1), wide=True)


def bottleneck_notes(scenario, results, samples):
    """Where the limit is, from CPU use against the server's thread budget and from rejections."""
    out = []
    st = scenario.get("setup", {})
    try:
        threads = float(st.get("server_threads", 0))
    except ValueError:
        threads = 0
    if not results:
        return out
    best = max(results, key=accepted_rps)
    res = run_resources(best, samples) if samples else None
    if res and threads:
        used = res["cpu_mean"] / 100
        if used < 0.7 * threads:
            out.append(f"Bottleneck: not the server. It averaged {used:.1f} of its {threads:.0f} worker threads "
                       f"({pct(used, threads)}), so the load generator or the closed-loop client count limits the "
                       f"result. Add clients (a sweep shows where throughput stops rising) before drawing conclusions about the server.")
        else:
            out.append(f"Bottleneck: server CPU. It averaged {used:.1f} of its {threads:.0f} worker threads "
                       f"({pct(used, threads)}); more clients only add queueing. Reduce CPU per request or add cores.")
    if any(r.get("rejected_rate", 0) > 0.01 for r in results):
        out.append("Breaking point reached: mailboxes filled and requests were rejected (HTTP 429).")
    elif all(r["actor_error_rate"] == 0 for r in results):
        out.append("No breaking point reached: no rejections or errors at this load. Run vu-sweep to find where latency or errors rise.")
    return out


def findings(results, calibrations, samples):
    """Plain-language observations a reader can act on, from this run's numbers only."""
    out = []
    ask = [r for r in results if r["op"] == "ask" and r.get("latency_us")]
    best = max(results, key=accepted_rps) if results else None
    if best:
        res = run_resources(best, samples) if samples else None
        if res:
            cores = res["cpu_mean"] / 100
            out.append(f"Best run ({run_name(best)}): {accepted_rps(best):,.0f} requests/s using {cores:.1f} cores on average "
                       f"(peak {res['cpu_peak'] / 100:.1f}), so {accepted_rps(best) / max(cores, 0.1):,.0f} requests/s per core and "
                       f"{us(res['cpu_us_per_request'])} of CPU per request. Lowering CPU per request is what raises throughput once the cores are busy.")
    for r in ask:
        floor = unloaded_p50(calibrations, r)
        p50 = r["latency_us"]["p50"]
        handler = (r.get("compute_us") or {}).get("p50", 0)
        if floor is not None and r["vus"] > 1:
            queue = max(0.0, p50 - floor)
            out.append(f"{run_name(r)}: median {us(p50)} = {us(floor)} unloaded + {us(queue)} queueing "
                       f"({pct(queue, p50)} of the time is waiting behind other requests). "
                       + ("The server is saturated: more clients only add queueing, so reduce per-request cost or add cores."
                          if queue > floor else "The server has headroom at this load."))
        busiest = max((x["vus"] for x in ask if x["actor_type"] == r["actor_type"]), default=0)
        if p50 and handler / p50 < 0.05 and r["vus"] == busiest:
            out.append(f"{run_name(r)}: the handler is {pct(handler, p50)} of the median; the actor's own code is not the bottleneck, "
                       "the cost is in moving the message (HTTP, routing, mailbox, scheduling).")
    for r in results:
        if r.get("rejected_rate", 0) > 0.01:
            out.append(f"{run_name(r)} ({r['op']}): {r['rejected_rate'] * 100:.0f}% of requests were rejected because the actor mailbox was full: the producers outrun the actor, which is backpressure rather than a failure.")
    for r in results:
        if r.get("actor_error_rate", 0) > 0:
            out.append(f"{run_name(r)}: {r['actor_error_rate'] * 100:.2f}% errors. Check the server log below.")
    return out


def series_by_kind(runs, key):
    """{actor kind: [(x, y)]} for the sweep charts; key(r) returns (x, y) or None."""
    out = {}
    for r in runs:
        point = key(r)
        if point is not None:
            out.setdefault(r["actor_type"], []).append(point)
    return out


def comparison_cards(results, samples):
    """One bar chart per measure with one bar per actor kind (at each kind's busiest run), so
    regular, virtual and durable actors can be compared on throughput, latency, CPU and memory."""
    kinds = sorted({r["actor_type"] for r in results})
    if len(kinds) < 2:
        return ""
    body = ""
    for op in sorted({r["op"] for r in results}):
        picked = {}
        for kind in kinds:
            runs = [r for r in results if r["actor_type"] == kind and r["op"] == op]
            if runs:
                picked[kind] = max(runs, key=lambda r: (r["vus"], -r["work"]))
        if len(picked) < 2:
            continue
        res = {k: (run_resources(r, samples) if samples else None) for k, r in picked.items()}
        lat = lambda k, q: (picked[k].get("latency_us") or {}).get(q)
        rows = lambda f: [(k, f(k)) for k in picked]
        cards = [
            hbar_chart(f"Throughput ({op}, requests/s)", rows(lambda k: accepted_rps(picked[k])), lambda v: f"{v:,.0f}", PALETTE[0]),
            hbar_chart(f"Latency p50 ({op})", rows(lambda k: lat(k, "p50")), us, PALETTE[2]),
            hbar_chart(f"Latency p99 ({op})", rows(lambda k: lat(k, "p99")), us, PALETTE[1]),
            hbar_chart(f"CPU per request ({op})", rows(lambda k: res[k]["cpu_us_per_request"] if res[k] else None), us, PALETTE[3]),
            hbar_chart(f"Server memory, peak RSS ({op})", rows(lambda k: res[k]["rss_max"] if res[k] else None), lambda v: f"{v:.0f} MB", PALETTE[4]),
            hbar_chart(f"Memory growth during the run ({op})", rows(lambda k: res[k]["rss_growth"] if res[k] else None), lambda v: f"{v:+.0f} MB", PALETTE[5]),
            hbar_chart(f"Rejected, mailbox full ({op})", rows(lambda k: picked[k].get("rejected_rate", 0) * 100), lambda v: f"{v:.1f}%", PALETTE[6]),
        ]
        vus = ", ".join(f"{k} at {picked[k]['vus']} VUs" for k in picked)
        body += f'<p class="note">{esc(op)}: each bar is that actor kind\'s busiest run ({esc(vus)}).</p><div class="grid">{"".join(cards)}</div>'
    return body


def sweep_cards(results, samples):
    """Curves over the number of concurrent clients (VUs), one line per actor kind."""
    body = ""
    for (op, work) in sorted({(r["op"], r["work"]) for r in results}):
        runs = [r for r in results if r["op"] == op and r["work"] == work]
        by_kind = {}
        for r in runs:
            by_kind.setdefault(r["actor_type"], []).append(r)
        if not any(len(v) > 1 for v in by_kind.values()):
            continue
        res = {r["label"]: (run_resources(r, samples) if samples else None) for r in runs}
        verdicts = []
        for kind, rs in by_kind.items():
            k = knee(sorted(rs, key=lambda r: r["vus"]))
            verdicts.append(f"{kind}: " + (f"saturates at {k} VUs (throughput gains under 5% beyond)" if k else "no saturation reached"))
        title = f"{op}" + (f", handler work {work}" if work else "")
        pts = lambda f: series_by_kind(runs, f)
        cards = [
            line_chart(f"Throughput · {title}", pts(lambda r: (r["vus"], accepted_rps(r))), "concurrent clients (VUs)", "accepted requests/s", logx=True),
            line_chart(f"Latency p50 · {title}", pts(lambda r: (r["vus"], r["latency_us"]["p50"]) if r.get("latency_us") else None), "concurrent clients (VUs)", "µs", logx=True),
            line_chart(f"Latency p99 · {title}", pts(lambda r: (r["vus"], r["latency_us"]["p99"]) if r.get("latency_us") else None), "concurrent clients (VUs)", "µs", logx=True),
            line_chart(f"CPU per request · {title}", pts(lambda r: (r["vus"], res[r["label"]]["cpu_us_per_request"]) if res[r["label"]] else None), "concurrent clients (VUs)", "µs of CPU", logx=True),
            line_chart(f"Server CPU, peak · {title}", pts(lambda r: (r["vus"], res[r["label"]]["cpu_peak"]) if res[r["label"]] else None), "concurrent clients (VUs)", "CPU % (100 = one core)", logx=True),
            line_chart(f"Server memory, peak RSS · {title}", pts(lambda r: (r["vus"], res[r["label"]]["rss_max"]) if res[r["label"]] else None), "concurrent clients (VUs)", "MB", logx=True),
        ]
        body += (f'<p class="note"><b>{esc(title)}</b> — {esc("; ".join(verdicts))}. Throughput that stops rising while latency keeps '
                 f'growing is queueing.</p><div class="grid">{"".join(cards)}</div>')
    return body


def work_cards(results):
    """How latency and throughput change as the handler does more computation."""
    body = ""
    for (op, vus) in sorted({(r["op"], r["vus"]) for r in results}):
        runs = [r for r in results if r["op"] == op and r["vus"] == vus]
        if len({r["work"] for r in runs}) < 2:
            continue
        compute = {}
        for r in runs:
            if r.get("compute_us") and r.get("coordination_us"):
                compute.setdefault(r["actor_type"] + " compute", []).append((r["work"], r["compute_us"]["p50"]))
                compute.setdefault(r["actor_type"] + " coordination", []).append((r["work"], r["coordination_us"]["p50"]))
        cards = [
            line_chart(f"Throughput vs handler work · {op}, {vus} VUs", series_by_kind(runs, lambda r: (r["work"], accepted_rps(r))), "handler loop iterations", "accepted requests/s"),
            line_chart(f"Latency p50 vs handler work · {op}, {vus} VUs", series_by_kind(runs, lambda r: (r["work"], r["latency_us"]["p50"]) if r.get("latency_us") else None), "handler loop iterations", "µs"),
            line_chart(f"Compute and coordination p50 · {op}, {vus} VUs", compute, "handler loop iterations", "µs") if compute else "",
        ]
        body += f'<div class="grid">{"".join(cards)}</div>'
    return body


def bench_cards(run_dir):
    """The in-process benchmark (no HTTP) as charts: tell, ask, idempotency and outbox."""
    path = os.path.join(run_dir, "bench.json")
    if not os.path.exists(path):
        return ""
    bench = load_json(path)
    cards = []
    if bench.get("tell", {}).get("runs"):
        runs = bench["tell"]["runs"]
        cards.append(hbar_chart("tell throughput (messages/s)", [(f"{r['senders']} sender(s)", r["per_sec"]) for r in runs], lambda v: f"{v:,.0f}"))
        cards.append(hbar_chart("tell enqueue latency p50 / p99", [(f"{r['senders']} sender(s) p50", r["enqueue_latency"].get("p50_us")) for r in runs]
                                + [(f"{r['senders']} sender(s) p99", r["enqueue_latency"].get("p99_us")) for r in runs], us, PALETTE[2]))
    if bench.get("ask", {}).get("runs"):
        runs = bench["ask"]["runs"]
        cards.append(hbar_chart("ask throughput (round trips/s)", [(f"{r['askers']} asker(s)", r["per_sec"]) for r in runs], lambda v: f"{v:,.0f}"))
        cards.append(hbar_chart("ask round trip p50 / p99", [(f"{r['askers']} asker(s) p50", r["round_trip_latency"].get("p50_us")) for r in runs]
                                + [(f"{r['askers']} asker(s) p99", r["round_trip_latency"].get("p99_us")) for r in runs], us, PALETTE[2]))
    if bench.get("idempotency", {}).get("modes"):
        modes = bench["idempotency"]["modes"]
        cards.append(hbar_chart("mailbox throughput by deduplication mode (messages/s)", [(m["mode"], m["per_sec"]) for m in modes], lambda v: f"{v:,.0f}", PALETTE[4]))
        cards.append(hbar_chart("mailbox CPU per message by deduplication mode", [(m["mode"], m["cpu_us_per_message"]) for m in modes], us, PALETTE[3]))
    outbox = {k: v for k, v in (bench.get("outbox") or {}).items() if isinstance(v, dict)}
    if outbox:
        cards.append(hbar_chart("outbox vs direct tell: throughput (messages/s)", [(k, v["per_sec"]) for k, v in outbox.items()], lambda v: f"{v:,.0f}", PALETTE[0]))
        cards.append(hbar_chart("outbox vs direct tell: enqueue to handled p50", [(k, v["enqueue_to_handled"].get("p50_us")) for k, v in outbox.items()], us, PALETTE[1]))
    return f'<div class="grid">{"".join(c for c in cards if c)}</div>' if cards else ""


def all_metrics_card(run_dir, results):
    """Every metric the node reported in the mid-run snapshot, as the node recorded it."""
    for r in reversed(results):
        snap = load_snapshot(run_dir, r["label"])
        table = (snap or {}).get("embedded_metrics_table") or {}
        if table.get("metrics"):
            break
    else:
        return ""
    grouped = {}
    for m in table["metrics"]:
        grouped.setdefault(m["name"], []).append(m)
    rows = []
    for name in sorted(grouped):
        ms = grouped[name]
        quant = [m for m in ms if "quantile" in m["labels"]]
        if quant:
            by_q = {}
            for m in quant:
                by_q[m["labels"]["quantile"]] = max(by_q.get(m["labels"]["quantile"], 0), m["value"])
            value = "  ".join(f"p{float(q) * 100:g} {by_q[q] * 1e6:,.1f} µs" for q in sorted(by_q))
            kind = "timer"
        else:
            value = f"{sum(m['value'] for m in ms):,.0f}"
            kind = "total" if name.endswith("_total") else "gauge"
        rows.append([name, kind, len(ms), value])
    return card("Every metric the node reported (mid-run snapshot)",
                '<details><summary>show all ' + str(len(rows)) + " metrics</summary>"
                + html_table(["metric", "kind", "series", "value (all series combined)"], rows) + "</details>",
                wide=True, note="Counters are totals since the server started; timers are the server's own summaries.")


CSS = """
*{box-sizing:border-box}
body{margin:0;font:14px/1.45 -apple-system,Segoe UI,Helvetica,Arial,sans-serif;color:#1f2937;background:#eef1f5;display:flex;min-height:100vh}
nav{width:210px;background:#0f1b33;color:#cbd5e1;padding:18px 0;position:sticky;top:0;height:100vh;flex:none}
nav .brand{color:#fff;font-weight:700;font-size:16px;padding:0 20px 2px}nav .run{padding:0 20px 18px;font-size:11px;color:#8aa0c4;border-bottom:1px solid #22304f}
nav a{display:block;padding:9px 20px;color:#cbd5e1;text-decoration:none;font-weight:500}nav a:hover{background:#1a2a4d;color:#fff}
.page{flex:1;min-width:0}
header{background:#fff;padding:12px 24px;border-bottom:1px solid #dde3ec;display:flex;gap:10px;align-items:baseline;flex-wrap:wrap}
header b{font-size:17px}header span{color:#6b7280;font-size:12px}
main{padding:20px 24px;max-width:1500px}
h2{font-size:12px;letter-spacing:.08em;text-transform:uppercase;color:#6b7280;margin:26px 0 10px}
.tiles{display:grid;grid-template-columns:repeat(auto-fit,minmax(170px,1fr));gap:12px}
.tile{background:#fff;border:1px solid #dde3ec;border-radius:4px;padding:12px 16px 10px;text-align:center}
.tl{font-weight:600;text-align:left}.tv{font-size:34px;font-weight:600;margin:10px 0 2px;color:#111827}.tv small{font-size:14px;margin-left:4px;color:#374151;font-weight:500}
.ts{color:#6b7280;font-size:12px}.tile.bad .tv{color:#c9302c}.tile.good .tv{color:#18794e}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(480px,1fr));gap:12px}
.card{background:#fff;border:1px solid #dde3ec;border-radius:4px;padding:12px 16px}.card.wide{grid-column:1/-1}
.card h3{margin:0 0 6px;font-size:14px;font-weight:600}.note{color:#6b7280;font-size:12px;margin:0 0 8px}
svg{width:100%;height:auto;display:block}
.ax{font-size:10px;fill:#6b7280}.al{font-size:10.5px;fill:#4b5563}.grid line,line.grid{stroke:#e5e9f0}.ref{stroke:#e5484d;stroke-dasharray:4 3}
.band0{fill:#2f6fed;opacity:.06}.band1{fill:#f5a524;opacity:.08}
.legend{font-size:12px;color:#4b5563;margin-top:4px}.legend span{margin-right:14px;white-space:nowrap}
.legend i{display:inline-block;width:10px;height:10px;border-radius:2px;margin-right:5px;vertical-align:-1px}
.scroll{overflow-x:auto}table{border-collapse:collapse;width:100%;font-size:13px}
th{font-weight:600;text-align:right;border-bottom:2px solid #dde3ec;padding:6px 10px;color:#374151;white-space:nowrap}
td{text-align:right;border-bottom:1px solid #eef1f5;padding:6px 10px;white-space:nowrap}
td:first-child,th:first-child{text-align:left}tr:hover td{background:#f7f9fc}.kv td,.kv th{text-align:left;white-space:normal}
summary{cursor:pointer;color:#2f6fed;margin:4px 0 8px}ul.find{margin:0;padding-left:18px}ul.find li{margin:6px 0}
pre{background:#f7f9fc;border:1px solid #e5e9f0;border-radius:4px;padding:10px;overflow:auto;font-size:12px;margin:0}
"""


def dashboard(run_dir, scenario, all_results):
    """The whole run as one HTML page."""
    calibrations = {(r["actor_type"], r["op"]): r for r in all_results if r.get("calibration")}
    results = [r for r in all_results if not r.get("calibration")]
    # A sweep's own one-client run serves as the unloaded reference when there is no separate one.
    for r in results:
        if r["vus"] == 1 and r["work"] == 0:
            calibrations.setdefault((r["actor_type"], r["op"]), r)
    samples = read_metrics(run_dir)
    run_id = os.path.basename(run_dir.rstrip("/"))
    params = ", ".join(f"{k}={v}" for k, v in scenario["params"].items() if v != "")
    sections = []  # (anchor, title, html)

    if results:
        best = max(results, key=accepted_rps)
        res_best = run_resources(best, samples) if samples else None
        lat = [r["latency_us"] for r in results if r.get("latency_us")]
        floor = unloaded_p50(calibrations, best)
        p50 = min((l["p50"] for l in lat), default=None)
        p99 = max((l["p99"] for l in lat), default=None)
        tiles = [kpi("Throughput", f"{accepted_rps(best):,.0f}", "req/s", f"peak, accepted ({run_name(best)})")]
        tiles += [kpi("Latency p50", *split_value(us(p50)), "best run"), kpi("Latency p99", *split_value(us(p99)), "worst run")]
        if floor is not None:
            tiles.append(kpi("Unloaded latency", *split_value(us(floor)), "one client, nothing queued"))
        if res_best:
            tiles += [kpi("CPU", f"{res_best['cpu_peak']:.0f}", "%", f"peak ({res_best['cpu_peak'] / 100:.1f} cores) at the best run"),
                      kpi("CPU per request", *split_value(us(res_best["cpu_us_per_request"])), "server CPU time"),
                      kpi("Memory", f"{res_best['rss_max']:.0f}", "MB", "server RSS at the best run")]
        rejected = max(r.get("rejected_rate", 0) for r in results)
        errors = max(r["actor_error_rate"] for r in results)
        tiles += [kpi("Rejected", f"{rejected * 100:.1f}", "%", "mailbox full (HTTP 429)", "bad" if rejected > 0.01 else "good"),
                  kpi("Errors", f"{errors * 100:.2f}", "%", "worst run", "bad" if errors > 0 else "good")]
        overview = f'<div class="tiles">{"".join(tiles)}</div>'
        overview += '<div class="grid" style="margin-top:12px">' + setup_card(scenario, results) + "</div>"
        notes = bottleneck_notes(scenario, results, samples) + findings(results, calibrations, samples)
        if notes:
            overview += '<div class="grid" style="margin-top:12px">' + card("What this run shows", '<ul class="find">' + "".join(f"<li>{esc(n)}</li>" for n in notes) + "</ul>", wide=True) + "</div>"
        overview += '<div class="grid" style="margin-top:12px">'
        overview += hbar_chart("Throughput by run (accepted requests/s)", [(run_name(r) + f" {r['op']}", accepted_rps(r)) for r in results], lambda v: f"{v:,.0f}")
        overview += hbar_chart("Latency p99 by run", [(run_name(r) + f" {r['op']}", (r.get("latency_us") or {}).get("p99")) for r in results], us, PALETTE[1])
        overview += "</div>"
        sections.append(("overview", "Overview", overview))

        header = ["actor", "op", "work", "VUs", "req/s", "p50", "p90", "p95", "p99", "p99.9", "max", "rejected", "errors", "RSS max", "CPU peak", "CPU/request"]
        rows = []
        for r in results:
            l, rr = r["latency_us"] or {}, (run_resources(r, samples) if samples else None)
            rows.append([r["actor_type"], r["op"], r["work"], r["vus"], f"{accepted_rps(r):,.0f}", us(l.get("p50")), us(l.get("p90")),
                         us(l.get("p95")), us(l.get("p99")), us(l.get("p999")), us(l.get("max")), f"{r.get('rejected_rate', 0) * 100:.1f}%",
                         f"{r['actor_error_rate'] * 100:.2f}%", f"{rr['rss_max']:.0f} MB" if rr else "n/a",
                         f"{rr['cpu_peak']:.0f}%" if rr else "n/a", us(rr["cpu_us_per_request"]) if rr else "n/a"])
        note = ("Closed-loop load: each client sends its next request when the reply arrives, so once the server saturates, "
                "latency is about VUs / req/s. Rejected = HTTP 429 (mailbox full), excluded from latency and req/s.")
        sections.append(("runs", "Every run", '<div class="grid">' + card("Latency and resources per run", html_table(header, rows), wide=True, note=note) + "</div>"))

        comparison = comparison_cards(results, samples)
        if comparison:
            sections.append(("compare", "Compare actor kinds", comparison))
        sweeps = sweep_cards(results, samples)
        if sweeps:
            sections.append(("scalability", "Scalability by load", sweeps))
        else:
            sections.append(("scalability", "Scalability by load", '<div class="grid">' + card(
                "Not measured in this run", "<p>This run used one load level, so there is no curve of latency, throughput, CPU and memory "
                "against the number of clients. Run <code>--scenario vu-sweep</code> (1 to 1000 VUs) for those tables and charts.</p>", wide=True) + "</div>"))
        works = work_cards(results)
        if works:
            sections.append(("work", "Handler computation", works))

        rows3 = breakdown_rows(run_dir, results, calibrations)
        if rows3:
            parts = [p for p in STAGES + ["HTTP and queueing"] if any(p in v for _, v in rows3)]
            explain = ("<b>handler</b> is the actor's own code. <b>framework</b> is the node's own timers (mailbox hand-over, scheduling, "
                       "routing). <b>HTTP floor</b> is what one request costs with nothing else running, minus those two (HTTP, JSON, socket). "
                       "<b>queueing</b> is the extra time under load: waiting behind other requests. Where the bar is mostly queueing, "
                       "the server is saturated; where it is mostly HTTP floor, the front end is the cost, not the actor framework.")
            if not calibrations:
                explain += " No unloaded run exists in this report, so HTTP floor and queueing are shown together."
            sections.append(("coordination", "Coordination cost", '<div class="grid">' + stacked_bars("Median latency by stage", rows3, parts) + "</div>" + f'<p class="note">{explain}</p>'))

        srv_rows = []
        for r in results:
            snap = load_snapshot(run_dir, r["label"])
            if not snap:
                continue
            q = lambda name, qt: us((snapshot_quantile(snap, name, qt) or 0) * 1e6)
            srv_rows.append([run_name(r), q("plexspaces_actor_message_processing_duration_seconds", "0.5"), q("plexspaces_actor_message_processing_duration_seconds", "0.9"),
                             q("plexspaces_actor_message_routing_duration_seconds", "0.5"), q("plexspaces_actor_message_routing_duration_seconds", "0.9"),
                             f"{snapshot_total(snap, 'plexspaces_mailbox_enqueue_total', outcome='accepted'):,.0f}",
                             f"{snapshot_total(snap, 'plexspaces_mailbox_enqueue_total', outcome='rejected'):,.0f}",
                             f"{snapshot_total(snap, 'plexspaces_actor_messages_processed_total'):,.0f}",
                             f"{snapshot_total(snap, 'plexspaces_actor_pending_asks_inflight'):,.0f}",
                             f"{snapshot_total(snap, 'plexspaces_actor_active'):,.0f}"])
        cards = "".join(timeseries_cards(run_dir, results))
        if srv_rows:
            cards += card("Server snapshot at mid-run", html_table(["run", "processing p50", "processing p90", "routing p50", "routing p90", "mailbox accepted",
                                                                     "mailbox rejected", "messages processed", "asks in flight", "actors"], srv_rows),
                          wide=True, note="From the node's metrics endpoint. Timers are the server's summaries; counters are totals since the server started.")
        cards += all_metrics_card(run_dir, results)
        sections.append(("server", "Server metrics over time (shaded bands = runs)", f'<div class="grid">{cards}</div>'))
    else:
        sections.append(("server", "Server metrics over time", f'<div class="grid">{"".join(timeseries_cards(run_dir, []))}</div>'))

    fp_cards, fp_note = footprint_cards(run_dir)
    if not fp_cards:
        sections.append(("actors", "Cost of an actor", '<div class="grid">' + card(
            "Not measured in this run", "<p>Memory per actor needs actors added in steps while memory is read. Run "
            "<code>--scenario actor-sweep</code> (1,000 up to 1,000,000 actors, in process) for bytes per actor and "
            "ask latency by actor count.</p>", wide=True) + "</div>"))
    if fp_cards:
        sections.append(("actors", "Cost of an actor", f'<p class="note">{esc(fp_note)}</p><div class="grid">{"".join(fp_cards)}</div>'))
    bench = bench_section(run_dir)
    bench_html = bench_cards(run_dir)
    if bench:
        bench_html += '<div class="grid">' + card("actor_bench output", "<pre>" + esc(bench.split("```")[1]) + "</pre>", wide=True) + "</div>"
    if bench_html:
        sections.append(("bench", "In-process benchmark", bench_html))
    other = other_results_section(run_dir)
    if other:
        sections.append(("other", "Other results", '<div class="grid">' + card("Scenario output", "<pre>" + esc(other) + "</pre>", wide=True) + "</div>"))
    log = server_log_section(run_dir)
    if log:
        sections.append(("log", "Server log", '<div class="grid">' + card("Errors and warnings", "<pre>" + esc(log.replace("## Server log\n\n", "")) + "</pre>", wide=True) + "</div>"))

    nav = "".join(f'<a href="#{a}">{esc(t.split(" (")[0])}</a>' for a, t, _ in sections)
    body = "".join(f'<h2 id="{a}">{esc(t)}</h2>{h}' for a, t, h in sections)
    return ('<!doctype html><html lang="en"><meta charset="utf-8">'
            f'<title>{esc(scenario["scenario"])} · {esc(scenario["lang"])}</title><style>{CSS}</style>'
            f'<nav><div class="brand">PlexSpaces perf</div><div class="run">{esc(run_id)}</div>{nav}</nav>'
            f'<div class="page"><header><b>{esc(scenario["scenario"])}</b><span>{esc(scenario["lang"])}</span>'
            f'<span>{esc(scenario["description"])}</span><span>{esc(params)}</span></header><main>{body}</main></div></html>')


def load_stats():
    """stats.py next to this file, loaded by path because `python3 -I` leaves out the script's directory."""
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "stats.py")
    spec = importlib.util.spec_from_file_location("stats", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def replicate_main(run_dir, stats):
    """The report of a repeated run: its scenario and the spread of every metric across repetitions."""
    scenario = load_json(os.path.join(run_dir, "scenario.json"))
    table_md = stats.replicate_table(run_dir)
    params = ", ".join(f"{k}={v}" for k, v in scenario["params"].items() if v != "")
    title = f"# {scenario['scenario']} on {scenario['lang']} ({os.path.basename(run_dir.rstrip('/'))})"
    reps = ", ".join(os.path.basename(d) for d in stats.rep_dirs(run_dir))
    parts = [title, scenario["description"], f"Parameters: {params}",
             f"Repetitions (each has its own report.html): {reps}",
             table_md or "No repetition produced a comparable result.", bench_section(run_dir)]
    text = "\n\n".join(p for p in parts if p) + "\n"
    for name in ("report.md", "report.txt"):
        with open(os.path.join(run_dir, name), "w") as f:
            f.write(text)
    page = (f'<!doctype html><html lang="en"><meta charset="utf-8"><title>{esc(scenario["scenario"])} · repeated</title>'
            f'<style>{CSS}</style><div class="page"><header><b>{esc(scenario["scenario"])}</b>'
            f'<span>{esc(scenario["lang"])}</span><span>{esc(scenario["description"])}</span></header>'
            f'<main><div class="grid">{card("Repetitions", "<pre>" + esc(table_md) + "</pre>", wide=True)}</div></main></div></html>')
    with open(os.path.join(run_dir, "report.html"), "w") as f:
        f.write(page)
    print(text)


def main(run_dir):
    stats = load_stats()
    if stats.rep_dirs(run_dir):
        return replicate_main(run_dir, stats)
    scenario = load_json(os.path.join(run_dir, "scenario.json"))
    every = echo_results(run_dir, scenario)
    results = [r for r in every if not r.get("calibration")]
    title = f"# {scenario['scenario']} on {scenario['lang']} ({os.path.basename(run_dir.rstrip('/'))})"
    params = ", ".join(f"{k}={v}" for k, v in scenario["params"].items() if v != "")
    parts = [title, scenario["description"], f"Parameters: {params}"]
    if results:
        parts += [latency_section(results), unloaded_section(every), split_section(results)]
    resources = resource_section(run_dir, results) if results else whole_run_resource_section(run_dir)
    parts += [resources, bench_section(run_dir), other_results_section(run_dir),
              server_log_section(run_dir)]
    text = "\n\n".join(p for p in parts if p) + "\n"
    for name in ("report.md", "report.txt"):
        with open(os.path.join(run_dir, name), "w") as f:
            f.write(text)
    with open(os.path.join(run_dir, "report.html"), "w") as f:
        f.write(dashboard(run_dir, scenario, every))
    print(text)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: report.py <run-dir>")
    main(sys.argv[1])
