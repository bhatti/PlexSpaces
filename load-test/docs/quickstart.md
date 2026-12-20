# Load Test Quick Start — Perf Iteration Guide

Goal: find bottlenecks, fix them, prove the fix. One command to run, one command to analyze, one command to compare.

---

## One-time setup

```bash
# Install k6 (macOS)
brew install k6

# Build everything (only rebuilds what's stale — safe to re-run)
bash load-test/build.sh

# Or build specific targets:
bash load-test/build.sh server embedded        # native binaries only (fastest)
bash load-test/build.sh python go typescript rust-wasm  # WASM actors
```

To force a rebuild of a specific artifact: `rm target/release/perf_actor` then `bash load-test/build.sh embedded`.

---

## Step 1 — Smoke test (30 seconds, verify nothing is broken)

```bash
bash load-test/k6/run.sh --lang rust-embedded --scenario smoke --start-server --no-auth
bash load-test/k6/run.sh --list-scenarios     # every scenario and what it measures
```

Every run is one scenario (`load-test/scenarios/<name>.yaml`) on one language; both flags are required. `--start-server` builds and starts the servers the language needs (rust-embedded needs only its own actor server; WASM languages also start the main server), warms up actors, runs k6, then stops them. Repeat the command with `--lang go`, `--lang python`, ... for the other languages.

**Pass criteria**: 0% errors.

---

## Step 2 — Establish a baseline

One scenario per language, each with a fresh server and clean DB:

```bash
bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario tell-regular --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario actor-kinds --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario framework --no-auth
bash load-test/k6/run.sh --lang go --scenario ask-regular --start-server --no-auth
```

Output lands in `load-test-data/<run-id>/lang-<name>/` (server log, metrics CSV, snapshots, k6 output) with `report.html` (the dashboard) and `report.md` next to it.

Valid `--lang` values: `rust-embedded`, `rust-wasm`, `go`, `typescript`, `python`.

---

## Step 3 — Analyze the run

`run.sh` prints the report at the end and saves it as `load-test-data/<run-id>/report.md`
(`report.txt` is the same text). To print it again:

```bash
python3 -I load-test/reports/report.py load-test-data/<run-id>
```

The report has: latency percentiles of a request, how much of an `ask` is computation (the
handler) versus coordination (the framework), RSS and CPU footprint with CPU time per request,
and the in-process framework tables (bytes per actor, tell/ask, idempotency, outbox) when the
scenario includes them. To compare languages, run the same scenario once per language and put
the reports side by side.

---

## Step 4 — Memory and WASM diagnostics

**RSS delta from metrics.csv** (delta should stay under 50 MB, not grow gigabytes):

```bash
awk -F',' 'NR>1 && $4!="" {
    if ($4+0 > max) max=$4+0
    if (min=="" || $4+0 < min) min=$4+0
  } END { printf "min=%.0fMB  max=%.0fMB  delta=%.0fMB\n", min, max, max-min }' \
  load-test-data/<run-id>/lang-<name>/metrics.csv
```

**Live dashboard (second terminal, while a test is running)**:

```bash
bash load-test/monitoring/monitor.sh --interval 5
```

---

## Step 5 — Find the bottleneck (scale ramp + flamegraph)

Start with rust-embedded — it isolates framework overhead from WASM cost:

```bash
bash load-test/k6/run.sh \
  --start-server --no-auth \
  --lang rust-embedded --scenario ask-1000 \
  --profile --profile-interval 60
```

Runs 1000 VUs for the scenario's duration (`ask-1000` is retired but still runnable; copy it and raise `vus` to find the ceiling). Stops if the memory watchdog fires (default 8192 MB). Flamegraphs captured every 60s.

**Open the flamegraph**:
```bash
# macOS — drag and drop to https://profiler.firefox.com
ls load-test-data/*/flamegraph-*/cpu-profile-*.json

# Linux — open SVG in browser
ls load-test-data/*/flamegraph-*/flamegraph-cpu-*.svg
```

Wide horizontal bars = hot code paths. Look for: unexpected allocators, lock contention, WASM interpreter, `prost` deserialization.

---

## Step 6 — Fix, re-run, compare

```bash
# After your fix:
bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth
# → new run-id e.g. 20260728-160000 (use the same scenario and language as the baseline)

# Compare — regressions >10% flagged ⚠, improvements marked ✓
bash load-test/reports/compare.sh \
  load-test-data/20260728-143000 \
  load-test-data/20260728-160000

# Stricter: flag anything >5% regression
bash load-test/reports/compare.sh \
  load-test-data/20260728-143000 \
  load-test-data/20260728-160000 \
  --threshold 5
```

`compare.sh` also prints the RSS delta for each language in both runs — the key proof a memory leak is fixed.  
Exits with code 1 if any regressions found (CI-friendly).

Two single runs differ by noise as well as by your change. To tell them apart, repeat each side:

```bash
bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth --repeat 3
# change the code, then the same command again, and compare the two run directories:
bash load-test/reports/compare.sh load-test-data/<before> load-test-data/<after> --threshold 5
```

With 3 or more repetitions on both sides `compare.sh` flags a metric only when Welch's t-test finds
the difference significant (p < 0.05) and it is beyond the threshold. The report of a repeated run
shows each metric's median, min, max and IQR, and marks a metric `noisy` when its IQR is above 10 %
of its median: do not trust a comparison on a noisy metric until the machine is quiet.

---

## Reference — what the numbers mean

| Observation | Interpretation | Where to dig |
|-------------|---------------|-------------|
| RSS grows linearly at constant VUs | Memory leak | `delta=` in metrics.csv; flamegraph allocations |
| rust-wasm several times slower than rust-embedded | Guest call and host-call marshalling overhead (the Store-per-message cold start was removed 2026-12-17) | `plexspaces_wasm_component_message_duration_seconds` and `docs/wasm-performance.md` |
| go/typescript slower (earlier runs: 10–25×) | Language runtime inside the guest; re-measure after the persistent-store change | Same |
| python slower (earlier runs: 40–50×) | Componentize-py interpreter inside the guest; re-measure after the persistent-store change | Same |
| All WASM variants equally slow | WASM sandbox cost, not language | PendingAsks contention, mailbox depth |
| p99 >> p95 (long tail) | Lock contention or GC pause | flamegraph: `parking_lot`, `tokio::sync` |
| Error rate > 0 at low VUs | Actor not found or ask timeout | k6 log in `lang-<name>/*.log` |
| Error rate spikes at high VUs | Mailbox overflow | Server log: `lang-<name>/server.log` |
| Latency degrades across all languages | Tokio thread pool saturated | flamegraph: `tokio::runtime` |

---

## Reference — useful one-liners

```bash
# All run IDs collected
ls load-test-data/

# Raw k6 output for a language
cat load-test-data/<run-id>/lang-go/kv_http_go.log

# Server errors for a language
grep -c ERROR load-test-data/<run-id>/lang-python/server.log

# RSS peak for each language in a run
for d in load-test-data/<run-id>/lang-*/; do
  lang=$(basename "$d" | sed 's/lang-//')
  csv="$d/metrics.csv"
  [ -f "$csv" ] || continue
  peak=$(awk -F',' 'NR>1{r=$4+$6; if(r>m)m=r}END{printf "%.0fMB",m}' "$csv")
  printf "%-18s  %s\n" "$lang" "$peak"
done

# Watch RSS in real time (no monitor.sh needed)
watch -n 2 'ps aux | grep -E "perf_actor|plexspaces" | grep -v grep | \
  awk "{rss+=\$6} END {printf \"RSS: %.0f MB\n\", rss/1024}"'
```

---

## Iteration cycle at a glance

```
make fix  →  run.sh --lang L --scenario S  →  report.md  →  compare.sh  →  flamegraph  →  repeat
```

Each iteration takes 2–5 minutes. A high-VU scenario (`ask-1000`) is for finding the ceiling once the baseline is clean.
