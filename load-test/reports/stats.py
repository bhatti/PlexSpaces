# SPDX-License-Identifier: AGPL-3.0-or-later
"""Statistics for repeated load-test runs, standard library only.

Usage: python3 -I stats.py --selftest
       python3 -I stats.py compare <run-A> <run-B> <threshold-percent>
       python3 -I stats.py single <run-A> <run-B> <threshold-percent>

`run.sh --repeat N` writes `<run>/rep-1 .. rep-N`, each laid out like a single run. A metric that
varies by more than NOISY_IQR of its median between repetitions is `noisy`. `compare` calls a
metric worse only when the difference is statistically significant (Welch's t-test at ALPHA) and
larger than the threshold, so run-to-run noise alone cannot fail a comparison.
"""
import glob
import json
import math
import os
import statistics
import sys

ALPHA = 0.05
NOISY_IQR = 0.10
MIN_REPS = 3


def median(values):
    return statistics.median(values)


def iqr(values):
    """Interquartile range; 0 for fewer than two values."""
    if len(values) < 2:
        return 0.0
    q1, _, q3 = statistics.quantiles(values, n=4, method="inclusive")
    return q3 - q1


def is_noisy(values):
    """True when at least MIN_REPS values spread over more than NOISY_IQR of their median."""
    mid = median(values)
    return len(values) >= MIN_REPS and mid != 0 and iqr(values) > NOISY_IQR * abs(mid)


def _betacf(a, b, x):
    """Continued fraction of the incomplete beta function (modified Lentz)."""
    tiny = 1e-300
    qab, qap, qam = a + b, a + 1.0, a - 1.0
    c, d = 1.0, 1.0 - qab * x / qap
    d = 1.0 / (d if abs(d) > tiny else tiny)
    h = d
    for m in range(1, 300):
        m2 = 2 * m
        aa = m * (b - m) * x / ((qam + m2) * (a + m2))
        d = 1.0 + aa * d
        d = 1.0 / (d if abs(d) > tiny else tiny)
        c = 1.0 + aa / c
        c = c if abs(c) > tiny else tiny
        h *= d * c
        aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2))
        d = 1.0 + aa * d
        d = 1.0 / (d if abs(d) > tiny else tiny)
        c = 1.0 + aa / c
        c = c if abs(c) > tiny else tiny
        delta = d * c
        h *= delta
        if abs(delta - 1.0) < 1e-14:
            break
    return h


def _betainc(a, b, x):
    """Regularized incomplete beta function I_x(a, b)."""
    if x <= 0.0:
        return 0.0
    if x >= 1.0:
        return 1.0
    front = math.exp(
        math.lgamma(a + b) - math.lgamma(a) - math.lgamma(b) + a * math.log(x) + b * math.log1p(-x)
    )
    if x < (a + 1.0) / (a + b + 2.0):
        return front * _betacf(a, b, x) / a
    return 1.0 - front * _betacf(b, a, 1.0 - x) / b


def t_two_sided_p(t, df):
    """P(|T| >= |t|) for Student's t with `df` degrees of freedom."""
    return _betainc(df / 2.0, 0.5, df / (df + t * t))


def welch(a, b):
    """Welch's t-test of two samples: (t, degrees of freedom, two-sided p). Needs 2+ values each."""
    if len(a) < 2 or len(b) < 2:
        raise ValueError("Welch's t-test needs at least two values per sample")
    va, vb = statistics.variance(a) / len(a), statistics.variance(b) / len(b)
    diff = statistics.fmean(a) - statistics.fmean(b)
    if va + vb == 0.0:
        # No variance at all: the samples are equal or different with certainty.
        return (0.0, float(len(a) + len(b) - 2), 1.0) if diff == 0.0 else (math.copysign(math.inf, diff), math.inf, 0.0)
    t = diff / math.sqrt(va + vb)
    df = (va + vb) ** 2 / (va**2 / (len(a) - 1) + vb**2 / (len(b) - 1))
    return t, df, t_two_sided_p(t, df)


# ─── replicates of a run ──────────────────────────────────────────────────────

def rep_dirs(run_dir):
    return sorted(glob.glob(os.path.join(run_dir, "rep-*")), key=lambda p: int(p.rsplit("-", 1)[1]))


def _accepted_rps(r):
    return r["rps"] * (1 - r.get("rejected_rate", 0))


# metric name -> (extractor of an echo result, True when a larger value is better)
ECHO_METRICS = {
    "req/s": (_accepted_rps, True),
    "p50 µs": (lambda r: r["latency_us"]["p50"], False),
    "p99 µs": (lambda r: r["latency_us"]["p99"], False),
}


def echo_results(root):
    """{label: k6 echo result} under `root`'s lang-* directories, calibration runs excluded."""
    results = {}
    for path in sorted(glob.glob(os.path.join(root, "lang-*", "*.result.json"))):
        with open(path) as f:
            result = json.load(f)
        if result.get("latency_us") and not result.get("calibration"):
            results[os.path.basename(path).removesuffix(".result.json")] = result
    return results


def echo_samples(run_dir):
    """{(label, metric): [value per repetition]} of the k6 echo results of every repetition."""
    samples = {}
    for rep in rep_dirs(run_dir):
        for label, result in echo_results(rep).items():
            for name, (extract, _) in ECHO_METRICS.items():
                samples.setdefault((label, name), []).append(extract(result))
    return samples


# (bench.json section, field) -> (label, metric) of the group benchmarks
GROUP_METRICS = {
    ("process_group", "deliveries_per_sec"): ("process group", "deliveries/s"),
    ("process_group", "cpu_us_per_delivery"): ("process group", "cpu µs/delivery"),
    ("elastic_pool", "cycles_per_sec"): ("elastic pool", "cycles/s"),
    ("elastic_pool", "cpu_us_per_cycle"): ("elastic pool", "cpu µs/cycle"),
    ("shard_group", "operations_per_sec"): ("shard group", "ops/s"),
    ("shard_group", "cpu_us_per_shard_answer"): ("shard group", "cpu µs/answer"),
}
# Metrics where a larger value is better; every other metric is a cost.
BIGGER_IS_BETTER = {name for name, (_, better) in ECHO_METRICS.items() if better} | {"deliveries/s", "cycles/s", "ops/s"}


def bench_samples(run_dir):
    """{(label, metric): [value per repetition]} of the in-process benchmark sections."""
    samples = {}
    for rep in rep_dirs(run_dir):
        path = os.path.join(rep, "bench.json")
        if not os.path.exists(path):
            continue
        with open(path) as f:
            report = json.load(f)
        footprint = report.get("footprint")
        for level in footprint["levels"] if footprint else []:
            samples.setdefault((f"footprint @{level['actors']}", "bytes/actor"), []).append(level["bytes_per_actor"])
        for key in ("bytes_per_idle_mailbox", "bytes_per_queued_message"):
            if footprint and key in footprint["mailbox"]:
                samples.setdefault(("mailbox", key.replace("_", " ")), []).append(footprint["mailbox"][key])
        for (section, field), key in GROUP_METRICS.items():
            if section in report:
                samples.setdefault(key, []).append(report[section][field])
    return samples


def summarize(samples):
    """Rows (label, metric, reps, median, min, max, iqr, noisy) in a stable order."""
    return [
        (label, metric, len(v), median(v), min(v), max(v), iqr(v), is_noisy(v))
        for (label, metric), v in sorted(samples.items())
    ]


def replicate_table(run_dir):
    """Markdown of the per-metric spread across the repetitions of `run_dir`, or '' without any."""
    rows = summarize({**echo_samples(run_dir), **bench_samples(run_dir)})
    if not rows:
        return ""
    body = [
        f"| {label} | {metric} | {n} | {mid:,.1f} | {lo:,.1f} | {hi:,.1f} | {spread:,.1f} | {'noisy' if noisy else 'ok'} |"
        for label, metric, n, mid, lo, hi, spread, noisy in rows
    ]
    header = ["## Repetitions", "", f"{len(rep_dirs(run_dir))} repetitions; `noisy` = IQR above {NOISY_IQR:.0%} of the median.", "",
              "| run | metric | n | median | min | max | IQR | spread |", "|---|---|---|---|---|---|---|---|"]
    return "\n".join(header + body)


def compare(dir_a, dir_b, threshold_pct):
    """Prints a significance-gated comparison of two replicated runs; returns the regression count."""
    for d in (dir_a, dir_b):
        if len(rep_dirs(d)) < MIN_REPS:
            sys.exit(f"{d}: a significance test needs at least {MIN_REPS} repetitions (run.sh --repeat {MIN_REPS})")
    a, b = {**echo_samples(dir_a), **bench_samples(dir_a)}, {**echo_samples(dir_b), **bench_samples(dir_b)}
    print(f"  Replicated comparison: {len(rep_dirs(dir_a))} vs {len(rep_dirs(dir_b))} repetitions, "
          f"worse = significant (p < {ALPHA}) and more than {threshold_pct:g}% in the bad direction")
    print(f"  {'run':40} {'metric':24} {'A median':>12} {'B median':>12} {'change':>8} {'p':>7}  verdict")
    regressions = 0
    for key in sorted(set(a) & set(b)):
        label, metric = key
        va, vb = a[key], b[key]
        ma, mb = median(va), median(vb)
        change = (mb - ma) / ma * 100 if ma else 0.0
        _, _, p = welch(va, vb)
        better = metric in BIGGER_IS_BETTER
        bad = (change < -threshold_pct) if better else (change > threshold_pct)
        good = (change > threshold_pct) if better else (change < -threshold_pct)
        verdict = "ok"
        if p < ALPHA and bad:
            verdict, regressions = "⚠ REGRESSION", regressions + 1
        elif p < ALPHA and good:
            verdict = "✓ improved"
        elif bad:
            verdict = "not significant"
        if is_noisy(va) or is_noisy(vb):
            verdict += " (noisy)"
        print(f"  {label[-40:]:40} {metric:24} {ma:>12,.1f} {mb:>12,.1f} {change:>+7.1f}% {p:>7.3f}  {verdict}")
    if not set(a) & set(b):
        print("  (no run with the same label in both)")
    return regressions


def selftest():
    close = lambda got, want, tol=5e-4: abs(got - want) <= tol
    checks = []
    # Closed forms: df=1 (Cauchy) p = 1 - (2/pi) atan(t); df=2 p = 1 - t / sqrt(t^2 + 2).
    for t in (0.5, 1.0, 2.0, 5.0):
        checks.append((f"df=1 t={t}", close(t_two_sided_p(t, 1), 1 - 2 / math.pi * math.atan(t), 1e-9)))
        checks.append((f"df=2 t={t}", close(t_two_sided_p(t, 2), 1 - t / math.sqrt(t * t + 2), 1e-9)))
    # Classic table entries: the critical value of a two-sided test.
    for t, df, p in ((2.228, 10, 0.05), (3.169, 10, 0.01), (2.042, 30, 0.05), (1.960, 100000, 0.05)):
        checks.append((f"table t={t} df={df}", close(t_two_sided_p(t, df), p)))
    checks.append(("t=0 is certain", close(t_two_sided_p(0.0, 7), 1.0, 1e-12)))
    # Welch: the same sample, a clearly shifted one, and a constant one.
    base = [10.0, 10.5, 9.8, 10.2, 10.1]
    checks.append(("same sample", close(welch(base, base)[2], 1.0, 1e-9)))
    checks.append(("shifted sample", welch(base, [x + 2 for x in base])[2] < 1e-4))
    checks.append(("overlapping noise", welch(base, [10.1, 10.4, 9.9, 10.3, 10.0])[2] > 0.5))
    checks.append(("constant equal", welch([1, 1, 1], [1, 1, 1])[2] == 1.0))
    checks.append(("constant different", welch([1, 1, 1], [2, 2, 2])[2] == 0.0))
    # Spread.
    checks.append(("iqr", close(iqr([1, 2, 3, 4, 5]), 2.0, 1e-9)))
    checks.append(("noisy", is_noisy([10, 10, 30]) and not is_noisy([10, 10.1, 10.2])))
    checks.append(("two values are never noisy", not is_noisy([1, 100])))
    failed = [name for name, ok in checks if not ok]
    for name, ok in checks:
        print(f"  {'PASS' if ok else 'FAIL'}  {name}")
    print(f"{len(checks) - len(failed)}/{len(checks)} passed")
    return 1 if failed else 0


def compare_single(dir_a, dir_b, threshold_pct):
    """Prints a plain threshold comparison of two single runs (no significance test); returns the regression count."""
    a, b = echo_results(dir_a), echo_results(dir_b)
    print(f"  {'run':40} {'metric':8} {'A':>12} {'B':>12} {'change':>8}")
    regressions = 0
    for label in sorted(set(a) & set(b)):
        worse = []
        for name, (extract, bigger_is_better) in ECHO_METRICS.items():
            va, vb = extract(a[label]), extract(b[label])
            change = (vb - va) / va * 100 if va else 0.0
            bad = change < -threshold_pct if bigger_is_better else change > threshold_pct
            worse += [name] if bad else []
            print(f"  {label[-40:]:40} {name:8} {va:>12,.1f} {vb:>12,.1f} {change:>+7.1f}%{'  ⚠' if bad else ''}")
        regressions += bool(worse)
    if not set(a) & set(b):
        print("  (no echo run with the same label in both runs)")
    return regressions


def main(argv):
    if argv[1:2] == ["--selftest"]:
        return selftest()
    if len(argv) == 5 and argv[1] == "compare":
        regressions = compare(argv[2], argv[3], float(argv[4]))
        print(f"REGRESSIONS {regressions}")
        return 0
    if len(argv) == 5 and argv[1] == "single":
        print(f"REGRESSIONS {compare_single(argv[2], argv[3], float(argv[4]))}")
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv))
