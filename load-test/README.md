# PlexSpaces Load Tests

Purpose-built actors in all five supported languages, k6 test scripts covering HTTP, per-language server isolation, CPU flamegraph capture, a memory watchdog, and report scripts for tracking performance over time.

The goal is not just "does it pass?" — it is to find where the system slows down, capture a flamegraph showing why, and track improvement over time.

---

## Directory Layout

```
load-test/
├── build.sh                      Build all artifacts (release); skips up-to-date binaries
├── docs/
│   ├── quickstart.md             ← Start here: run → analyze → compare → fix cycle
│   └── test-plan.md              Full test plan: goals, test cases, acceptance criteria
├── apps/
│   ├── python/apps/perf_actor/   Python WASM actor
│   ├── go/apps/perf_actor/       Go (TinyGo) WASM actor
│   ├── typescript/apps/perf_actor/  TypeScript WASM actor
│   ├── rust/apps/perf_actor/     Rust WASM actor
│   └── rust/embedded/
│       ├── perf_actor/           Rust embedded actor server (native Tokio — the baseline); regular,
│       │                         virtual, durable and durable-mailbox actor kinds
│       └── actor_bench/          In-process framework benchmark (no HTTP)
├── scenarios/                    One YAML file per scenario, `base-*.yaml` shared keys, scenario.py (loader,
│                                 validator), test_scenario.py (its tests)
├── k6/
│   ├── common.js                 Shared helpers (auth, URLs, custom metrics)
│   ├── run.sh                    Main runner — builds, deploys, runs, reports
│   └── scenarios/
│       ├── echo_http.js          HTTP echo round-trip per language
│       ├── kv_http.js            KV put+get via HTTP
│       ├── spawn_lifecycle.js    Spawn → call → stop lifecycle
│       ├── ws_connections.js     WS capacity ramp via k6 (staged 50→2000)
│       └── actor_capacity.js     Max actors capacity via k6
├── scripts/                      Custom Node.js capacity scripts (no k6 dependency)
│   ├── package.json              npm manifest (ws dependency)
│   ├── actor_capacity.js         Spawn actors until RSS limit — N concurrent workers
│   ├── ws_capacity.js            Open WS connections until RSS limit — batched ramp
│   ├── check_toolchains.sh       Lists every missing tool for the chosen languages, with its install command
│   ├── core_api_matrix.sh        Ask, tell, spawn and memory per actor, embedded versus every guest, one report
│   ├── wasm_vs_embedded.sh       Same ask scenario on every language, one markdown table (see below)
│   └── summarize_matrix.py       Builds that table from the run reports (test_summarize_matrix.py)
├── profiling/
│   └── capture.sh                CPU flamegraph capture (samply/perf/macOS sample)
├── monitoring/
│   ├── collect.sh                Writes RSS/CPU/actor metrics to CSV every 5s (used by run.sh)
│   ├── guard.sh                  `guard.sh <limit_mb> <cmd...>`: kills the command's process tree above the RSS limit (ad-hoc runs, cargo-mutants); exit 137
│   └── monitor.sh                Live terminal dashboard — refreshes every N seconds
└── reports/
    ├── report.py                 The report of one run (report.html dashboard, report.md / report.txt), written by run.sh
    ├── compare.sh                Diff two runs and flag regressions (significance test for --repeat runs)
    ├── stats.py                  Median/IQR/Welch t-test for repeated runs (`--selftest`)
```

### Parked k6 scripts

Seven scripts in `k6/scenarios/` are run by no scenario (`echo_grpc.js`, `grpc_connections.js`, `kv_grpc.js`: gRPC variants that need the proto include paths; `ws_connections.js`: the Node.js `ws-capacity` client replaced it; `process_group.js`, `elastic_pool.js`, `shard_group.js`: they call REST routes no server serves and are replaced by the in-process `actor_bench` sections). Run one directly with `k6 run -e MAX_LEVEL=500 load-test/k6/scenarios/ws_connections.js`.

Reports land in **`load-test-data/<run-id>/lang-<name>/`** (gitignored) — one subdirectory per language, each with its own server log, metrics CSV, and k6 output files.

---

## Prerequisites

### Required

| Tool | Install |
|------|---------|
| k6 v2.1+ | macOS: `brew install k6` · Linux: see [k6 install docs](https://k6.io/docs/get-started/installation/) |

Build all artifacts (only rebuilds what's stale):
```bash
bash load-test/build.sh          # everything
bash load-test/build.sh server embedded   # native binaries only
bash load-test/build.sh python go         # WASM actors only
```

Running `build.sh` again is safe — it skips anything already up to date. To force a specific rebuild: `rm target/release/perf_actor` then re-run `build.sh embedded`.

### Per-language (WASM actors only)

| Language | Tools needed |
|----------|-------------|
| Python WASM | Python venv with plexspaces SDK: `pip install -e sdks/python` |
| Go WASM | TinyGo (`brew install tinygo`), wasm-tools, wasm-opt |
| TypeScript WASM | Node.js 20+, jco (`npm install -g @bytecodealliance/jco`) |
| Rust WASM | `rustup target add wasm32-wasip1`, wasm-tools |

### Node.js scripts (`scripts/`)

The `ws-capacity` and `actor-capacity` modes use plain Node.js scripts instead of k6. Install once before running them:

```bash
npm --prefix load-test/scripts install
```

No additional install is needed when using `run.sh` — it auto-installs on first run.

### Optional (flamegraphs)

| Tool | Platform | Purpose |
|------|----------|---------|
| `cargo install samply` | macOS | Best option — Firefox Profiler JSON |
| `perf` + `cargo install inferno` | Linux | SVG flamegraph from perf data |
| `sample` | macOS (built-in) | Fallback — no install needed |

---

## Quick Start

Every run is **one scenario on one language**. Both `--lang` and `--scenario` are required.

```bash
bash load-test/k6/run.sh --list-scenarios                       # what can run
bash load-test/k6/run.sh --lang rust-embedded --scenario smoke --start-server --no-auth
```

`rust-embedded` is a native server of its own (the `perf_actor` binary), so it needs no other
server. `rust-wasm`, `go`, `typescript` and `python` run as WASM apps on the main PlexSpaces
server. `--start-server` builds and starts the servers the language needs (and deploys its WASM
app), and stops them when the run ends. Without it, start them yourself (see Manual start) and
point `--port` / `--embedded-port` at them.

### Scenarios

A scenario is a small file in `load-test/scenarios/` (`<name>.yaml`: flat `key: value` lines)
that says what to run. A scenario that does not fit the language (for example durable actors on
Go) is rejected before anything is built.

| Scenario | What it measures |
|----------|------------------|
| `smoke` | 30 s sanity check: ask on a regular actor, 10 VUs. |
| `wasm-matrix` | Ask on one actor at 1, 10 and 100 VUs, 20 s each, on every language: the embedded-versus-WASM comparison (see "Embedded Rust versus WASM"). |
| `ask-regular`, `tell-regular` | Request-reply and fire-and-forget on pre-spawned in-memory actors, a VU ladder (1, 10, 50, 100, 200, 500, 1000; 15 s each) so the report shows latency, throughput, CPU and memory by client count and the knee. |
| `ask-1000`, `tell-1000` | *Retired, still runnable:* 1000 clients for 2 minutes (a soak); the 1000-VU step of `ask-regular` / `tell-regular` is the current measurement. |
| `actor-kinds` | Ask on **regular, virtual, durable and durable-mailbox** actors, side by side (rust-embedded). |
| `tell-kinds` | Tell on regular, durable and durable-mailbox actors, side by side (rust-embedded). |
| `compute-heavy` | *Retired, still runnable:* 100k handler iterations; `compute-vs-coordination` covers it. |
| `compute-vs-coordination` | Ask at handler work 0, 1k, 10k and 100k: where the time goes as compute grows. |
| `virtual-activation` | *Retired, still runnable:* the `virtual` kind of `actor-kinds` covers it. |
| `websockets-capacity` | WebSocket connections until the memory limit (Node.js client). `websockets` is retired (`run.sh` runs the same Node.js client for both). |
| `actor-capacity` | Spawn actors until the memory limit: bytes per actor. `max-actors` is retired (the same measurement through k6). |
| `shard-group` | In-process (no HTTP): 500 shards, 20 rounds of scatter-gather, all-reduce (SUM) and barrier; every shard's answer and the sum are checked (rust-embedded). |
| `process-group` | In-process (no HTTP): join 500 actors to a ProcessGroup, publish 100 messages to all, check every delivery (rust-embedded). |
| `elastic-pool` | In-process (no HTTP): clients cycle checkout and checkin on an ElasticPool of 10 to 200 workers; checkout latency under contention (rust-embedded). The pool scales up only when clients outnumber the 10 initial workers. |
| `kv`, `spawn` | Key-value operations; actor spawn and lifecycle. |
| `vu-sweep` | **Scalability:** ask at 1, 10, 50, 100, 200, 500 and 1000 VUs (30 s each): throughput and latency curves, the saturation point, CPU per request and memory per load level (rust-embedded). |
| `actor-sweep` | **Cost of an actor at scale:** idle actors from 1k up to 1M (stops at the memory budget): bytes per actor against the target, spawn rate, and whether ask latency degrades as the count grows (rust-embedded). |
| `framework` | In-process (no HTTP): bytes per actor, tell, ask, idempotency, outbox. |
| `idempotency`, `outbox` | *Retired, still runnable:* `framework` runs both sections. |

Process groups and pools are gRPC-only (no REST route serves them), so `process-group` and
`elastic-pool` are `actor_bench` sections like `framework`, not k6 runs; so is `shard-group`.

Fields a scenario can set: `description`, `kind` (`echo`, `kv`, `spawn`, `ws-connections`,
`ws-capacity`, `actor-capacity`, `max-actors`, `bench`), `op` (`ask` or `tell`), `actor`
(comma list of `regular`, `virtual`, `durable`, `durable-mailbox`), `vus` (a comma list sweeps them one run each), `duration` (`30s`, `2m`, `1h`), `work`
(comma list of handler loop iterations), `mem_limit_mb`, `bench_sections` (a list of `footprint`,
`tell`, `ask`, `idempotency`, `outbox`, `process-group`, `elastic-pool`, `shard-group`), `bench_messages`, `bench_actors` (idle-actor counts of the
footprint sweep),
`langs` (languages it may run on), `extends` and `retired_by`.

**Composition.** `extends: <name>` inherits every key of another scenario file; a key in the child
replaces the parent's value as a whole (comma lists are not merged), and a chain may be at most 4
deep. Files named `base-*.yaml` (`base-echo`, `base-bench`, `base-capacity`) hold shared keys only
and cannot be run or listed. `retired_by: <name>` keeps a scenario runnable and marks it in
`--list-scenarios` as superseded. `python3 -I load-test/scenarios/test_scenario.py` runs the loader's
tests. To add a scenario, copy a small one and change it, or extend a base.

Actor kinds: **regular** is pre-spawned and in memory. **virtual** activates on demand and is
deactivated when idle. **durable** journals its state (`durability` facet, SQLite journal).
**durable-mailbox** has a SQLite-backed mailbox with idempotency on, so a message with a repeated
key is delivered once and survives a restart. Durable kinds exist only in `rust-embedded`.

### What the report shows

Each run ends with `report.html` in `load-test-data/<run-id>/`: open it in a browser (one
self-contained file, no network). `report.md` and `report.txt` hold the same numbers as text and
are printed at the end of the run. The dashboard has:

- **Summary cards** (peak throughput, best median and worst p99 latency, unloaded latency, CPU, CPU per request, memory, rejected, errors) and a **What this run shows** list of plain-language findings (saturation, queueing share, CPU per core, rejections).
- **Scalability curves** when a scenario runs several VU levels (`ask-regular`, `tell-regular`, `actor-kinds`, `tell-kinds`, `virtual-activation` and `vu-sweep`; `smoke`, `ask-1000`, `tell-1000` and the compute scenarios stay pinned to one level): throughput, p50/p99 latency, CPU
  per request and memory against concurrent clients, with the saturation point named.
- **Compare actor kinds** (when a scenario runs several): one bar chart each for throughput, p50,
  p99, CPU per request, peak memory, memory growth and rejected share, one bar per kind.
- **Scalability by load:** lines per actor kind over the number of clients (throughput, p50, p99,
  CPU per request, peak CPU, peak memory), with the saturation point; **Handler computation:**
  latency and throughput against handler work, compute versus coordination.
- **In-process benchmark:** tell, ask, deduplication and outbox as charts.
- **Every metric the node reported:** the full mid-run metrics table, collapsed.
- **Coordination cost:** where the median ask goes: handler, framework (the node's own dispatch
  and routing timers), HTTP floor (the latency of one request with nothing queued, from the
  one-client reference run each echo scenario does first, minus the two above) and queueing (the
  extra time under load). This answers whether coordination cost is the framework, the HTTP
  front end or just a saturated server.
- **Server metrics over time:** every 5 s the collector records the node's own counters and
  timers (messages processed, mailbox accepted and rejected, asks in flight, processing and
  routing timers), drawn as charts with the runs shaded, plus a mid-run snapshot table.
- **CPU and memory over time**, and the **cost of an actor** chart (`actor-sweep`), with a
  projection of the memory one million actors would need.

Every echo scenario first runs a 10 s one-client reference per actor kind (`*_unloaded`), so a
scenario takes about 10 s longer per kind; it is the floor the dashboard subtracts to separate
request cost from queueing.

The text report has:

- **Latency of one request:** p50, p90, p95, p99, p99.9 and max in µs/ms per actor kind and
  operation, with requests per second and errors.
- **Computation versus coordination:** how much of an `ask` round trip is the handler running
  (compute, reported by the actor itself) and how much is the framework moving the message
  (coordination: HTTP, routing, mailbox, scheduling, reply). `work` makes the handler do more
  computation so you can see the split change.
- **Resource footprint:** server RSS (min, max, growth), CPU peak and mean, and CPU time per
  request.
- **Cost of an actor and of the mailbox** (`framework`, `idempotency`, `outbox` scenarios):
  bytes per idle actor, tell and ask latency, deduplication cost, outbox versus direct tell.
- **Capacity** (capacity scenarios) and a server log error/warning count.

### Per-language isolation

Each language test follows this sequence automatically (when `--start-server` is set):
1. Stop any running server
2. Wipe `~/plexspaces/apps` and `~/plexspaces/db/` (fresh DB, no stale registrations)
3. Start a clean server process
4. Deploy and activate the WASM app (or start the embedded actor binary)
5. Warm up actor instances
6. Run k6 and collect metrics into `lang-<name>/`
7. Stop the server

This ensures Go, TypeScript, and Python tests never contaminate each other's memory or DB state.

### Manual start (pre-built binaries)

```bash
# 1. Build everything that's stale (safe to re-run; skips up-to-date artifacts)
bash load-test/build.sh

# 2. Start embedded actor (no auth)
PLEXSPACES_DISABLE_AUTH=1 PERF_WARM_COUNT=10 RUST_LOG=info target/release/perf_actor 8092 &

# 3. Start main WASM server (no auth)
PLEXSPACES_DISABLE_AUTH=1 RUST_LOG=info target/release/plexspaces start \
  --node-id load-test-node-8091 --listen-addr 0.0.0.0:8091 &

# 4. Run a scenario against them (no --start-server: you manage the servers)
bash load-test/k6/run.sh --lang rust-embedded --scenario kv --no-auth

# 5. Open load-test-data/<run-id>/report.html (the same numbers are printed and saved as report.md)
```

### With auth (production-like)

```bash
PLEXSPACES_JWT_PUBLIC_KEY_FILE=certs/jwt-es256-pub.pem \
  PERF_WARM_COUNT=10 RUST_LOG=info target/release/perf_actor 8092 &
PLEXSPACES_JWT_PUBLIC_KEY_FILE=certs/jwt-es256-pub.pem \
  RUST_LOG=info target/release/plexspaces start \
  --node-id load-test-node-8091 --listen-addr 0.0.0.0:8091 &

bash load-test/k6/run.sh --lang rust-embedded --scenario smoke
```

---

## Scalability Tests

> **Capacity scenarios are destructive** (they push the server to its memory limit on purpose) and long-running (up to 60 min), so run them one at a time: `max-actors`, `websockets`, `websockets-capacity`, `actor-capacity`.

Four tests exist specifically to find the maximum capacity of the system — not throughput. Two use k6 (staged ramps, report thresholds); two use plain Node.js scripts (continuous loop until RSS limit, no k6 required). No artificial inter-scenario cooldown delays are inserted for these tests.

| Mode | Engine | Strategy |
|------|--------|----------|
| `ws-connections` | k6 | Staged ramp 50→2000 VUs, each level held for `STAGE_DURATION` |
| `max-actors` | k6 | rust-embedded: OOM ramp (60 min); WASM langs: 3-actor sanity check only |
| `ws-capacity` | Node.js | Batch-open connections every `RAMP_INTERVAL_MS` until RSS limit |
| `actor-capacity` | Node.js | N concurrent workers spawning actors until RSS limit (rust-embedded only) |

### Max WebSocket Connections — k6 (`--scenario websockets`, rust-embedded only)

Finds how many simultaneous thin-node WebSocket connections the embedded Rust actor can hold.

Each k6 VU:
1. Upgrades to WebSocket (`/ws`)
2. Sends `WsFrame{node_register: NodeRegistration{node_role: THIN}}` (binary protobuf)
3. Waits for `WsFrame{node_register_ack}` from the server
4. Holds the connection open, sending heartbeats every `HB_INTERVAL_MS`
5. Closes cleanly after `STAGE_DURATION`

Scale ramp: **50 → 100 → 250 → 500 → 1000 → 2000** connections, each level held for `STAGE_DURATION` (default 30s).

```bash
# Ramp to 2000 thin-node connections, 30s per level
bash load-test/k6/run.sh --lang rust-embedded --scenario websockets --start-server --no-auth

# Cap the ramp at 500 connections
k6 run -e MAX_LEVEL=500 load-test/k6/scenarios/ws_connections.js
```

**Key env vars for ws_connections.js**:

| Var | Default | Purpose |
|-----|---------|---------|
| `STAGE_DURATION` | `30s` | Hold each level for this long before stepping up |
| `HB_INTERVAL_MS` | `5000` | Milliseconds between heartbeats per connection |
| `CONN_TIMEOUT_S` | `10` | WebSocket upgrade timeout |
| `MAX_LEVEL` | `2000` | Highest VU count to ramp to |

**Prometheus metrics tracked**:
- `plexspaces_ws_thin_nodes_active` — current active thin-node WS connections (gauge, emitted on connect/disconnect)
- `plexspaces_ws_thin_node_registered_total` — lifetime registered count
- `plexspaces_ws_thin_node_unregistered_total` — lifetime unregistered count

All are available at `/api/v1/dashboard/metrics-table` (JSON). The `handleSummary` function reads `plexspaces_ws_thin_nodes_active` after the test to show the server's final count.

**Report columns explained**:
- `max_concurrent_thin_nodes` — k6-tracked peak (VU-side running counter; `values.max` = peak seen)
- `server_active_post_test` — server-side `plexspaces_ws_thin_nodes_active` gauge, read post-test (should be 0 after teardown)
- `upgrade_error_rate` — >10% = server rejecting new WS connections (capacity ceiling reached)
- `unexpected_drop_rate` — server closing connections that the test did not close

---

### Max Actors — k6 (`--scenario max-actors`, eager virtual actors)

`PERF_MAX_WS_SESSIONS=N` (environment of the embedded server) raises the `/ws` admission caps to N so `websockets-capacity` measures memory, not the default per-tenant cap of 256; `run.sh` sets it to 100000 for the WebSocket capacity scenarios unless you set it. The WebSocket ramp is set by `TARGET`, `BATCH_SIZE`, `RAMP_INTERVAL_MS` when `scripts/ws_capacity.js` is run directly; `run.sh` sets its own.

Finds the maximum number of actors the node can hold simultaneously before hitting the memory limit.

**Actor modes**:
- **eager** (the `regular` actor kind): each actor is a distinct named instance, activated on first request, never evicted. Every spawned actor stays alive. This is the true capacity test — counts ALL live actors.
- **virtual**: actors are managed by the VirtualActorManager with LRU eviction. Controlled by `PERF_MAX_VIRTUAL_POOL`. Set to 0 for unlimited (max-actors mode default).

```bash
# Eager + virtual, unlimited pool (edit `actor:` in the scenario to run one kind only)
bash load-test/k6/run.sh --lang rust-embedded --scenario max-actors --start-server --no-auth

# Higher memory limit (default is 2GB; 4GB for big machines)
k6 run -e MEMORY_LIMIT_MB=4096 load-test/k6/scenarios/actor_capacity.js

# Virtual actors with explicit pool cap (e.g. cap at 10000)
k6 run -e ACTOR_MODE=virtual -e PERF_MAX_VIRTUAL_POOL=10000 load-test/k6/scenarios/actor_capacity.js
```

**Key env vars for actor_capacity.js**:

| Var | Default | Purpose |
|-----|---------|---------|
| `ACTOR_MODE` | `eager` | `eager` = no eviction; `virtual` = LRU-evicted virtual actors |
| `BATCH` | `100` | Actors spawned per iteration |
| `MEMORY_LIMIT_MB` | `2048` | Stop when server RSS exceeds this (in MB) |
| `MAX_BATCHES` | `200` | Safety ceiling: stop after this many batches regardless |
| `SLEEP_BETWEEN_BATCHES_S` | `0.5` | Pause between batches to let RSS settle |
| `LANG` | `rust-embedded` | Target language (`rust-embedded`, `go`, `typescript`, `python`, `rust-wasm`) |

**Key env vars for the embedded actor binary (`perf_actor`)**:

| Var | Default | Purpose |
|-----|---------|---------|
| `PERF_MAX_VIRTUAL_POOL` | `100` | Max live virtual actor instances per type (LRU cap). Set `0` for unlimited. |
| `PERF_WARM_COUNT` | `10` | Number of actors pre-spawned at startup |

> **`max-actors` mode automatically sets `PERF_MAX_VIRTUAL_POOL=0`** (unlimited) so virtual actors accumulate without eviction. This is how 2000+ actors are observed. Regular `echo`/`kv` tests leave it at the default 100 to avoid runaway memory growth.

**Prometheus metrics tracked**:
- `plexspaces_actor_active{tenant_id,namespace}` — live actors per scope (gauge, moves when an actor registers or unregisters); the node total is the sum over its series
- `plexspaces_actor_spawn_total{tenant_id,namespace}` — lifetime spawn count

All readable via `/api/v1/dashboard/metrics-table` or `/api/v1/dashboard/nodes` (includes `active_actors` per node in heartbeat data).

**Report columns explained** (eager mode):
- `max_actors_spawned` — k6-tracked peak (actors confirmed spawned via 200 responses)
- `peak_rss` — server RSS at peak actor count
- `overhead_per_actor` — `(peak_rss - baseline_rss) / actors` in KB
- `vs_erlang_process` — overhead ratio vs Erlang's ~0.3KB per process

**Report columns explained** (virtual mode):
- `requested_total` — every POST attempt (even if evicted and re-activated)
- `live_at_peak` — maximum live actor count (the sum of `plexspaces_actor_active`) seen from the server
- `live_at_end` — final server-reported active count
- `evictions_detected` — `requested_total - live_at_end` (clamped to 0 if live ≥ requested)

---

### Max WebSocket Connections — Node.js (`--scenario websockets-capacity`, rust-embedded only)

Opens WebSocket connections in batches, ramping up until the server RSS exceeds the memory limit. Uses the same binary protobuf thin-node registration handshake as `ws-connections`. Each open connection sends periodic heartbeats.

```bash
# Default: batch 200, ramp every 300ms, stop at 90% of the scenario's mem_limit_mb (2GB)
bash load-test/k6/run.sh --lang rust-embedded --scenario websockets-capacity --start-server --no-auth

# Larger machine — 4GB limit
bash load-test/k6/run.sh --lang rust-embedded --scenario websockets-capacity --start-server --no-auth --mem-limit 4096

# Run directly (server must already be running)
cd load-test/scripts
WS_URL=ws://localhost:8092/ws BATCH_SIZE=500 RAMP_INTERVAL_MS=200 node ws_capacity.js
```

**Key env vars for `ws_capacity.js`**:

| Var | Default | Purpose |
|-----|---------|---------|
| `WS_URL` | `ws://localhost:8092/ws` | WebSocket endpoint |
| `TARGET` | `50000` | Maximum connections to attempt |
| `BATCH_SIZE` | `100` | Connections opened per ramp step |
| `RAMP_INTERVAL_MS` | `500` | Delay between batches (ms) |
| `HB_INTERVAL_MS` | `10000` | Heartbeat period per connection (ms) |
| `HOLD_DURATION_S` | `10` | Hold at peak before closing (s) |
| `MEMORY_LIMIT_MB` | `2048` | Abort when server RSS exceeds this |
| `STOP_PERCENT` | `90` | Stop at this % of MEMORY_LIMIT |
| `POLL_INTERVAL_MS` | `3000` | Monitor poll interval (ms) |

**Report columns**:
- `max_concurrent_conns` — local count of simultaneously open connections
- `max_server_ws_active` — `plexspaces_ws_thin_nodes_active` Prometheus gauge peak
- `overhead_per_conn` — `(peak_rss - baseline_rss) / max_conns` in KB

---

### Max Actors — Node.js (`--scenario actor-capacity`, all languages)

Spawns actors using N concurrent HTTP workers until the server RSS exceeds the memory limit. Actors are always **eager** (no LRU eviction) — every spawned actor stays alive. This gives the true capacity measurement.

```bash
# 2GB limit, rust-embedded
bash load-test/k6/run.sh --lang rust-embedded --scenario actor-capacity --start-server --no-auth

# More aggressive — 100 workers, 4GB limit
bash load-test/k6/run.sh --lang rust-embedded --scenario actor-capacity --start-server --no-auth \
  --mem-limit 4096 --concurrency 100

# Run directly (server must already be running)
cd load-test/scripts
CONCURRENCY=100 MEMORY_LIMIT_MB=3000 node actor_capacity.js

# WASM language
cd load-test/scripts
LANG=go BASE_URL=http://localhost:8091 MEMORY_LIMIT_MB=512 node actor_capacity.js
```

**Key env vars for `actor_capacity.js`**:

| Var | Default | Purpose |
|-----|---------|---------|
| `LANG` | `rust-embedded` | Target language |
| `CONCURRENCY` | `50` | Parallel spawn workers |
| `MEMORY_LIMIT_MB` | `2048` | Abort when server RSS exceeds this |
| `STOP_PERCENT` | `90` | Stop at this % of MEMORY_LIMIT |
| `POLL_INTERVAL_MS` | `3000` | Monitor poll interval (ms) |
| `MAX_DURATION_S` | `1800` | Wall-clock timeout (30m) |
| `BASE_URL` | `http://localhost:8092` | Server URL |

**Report columns**:
- `max_live_actors` — server-reported peak active actor count
- `spawns_confirmed` — total HTTP 200 responses (actor activations)
- `overhead_per_actor` — `(peak_rss - baseline_rss) / live_actors` in KB
- `spawn_rps` — actor activations per second (at N concurrent workers)

> **Spawn throughput**: with `CONCURRENCY=50` and ~10ms server-side activation, expect ~2000–5000 actors/sec — far more than the old sequential 1-VU k6 design (~33/sec). Increase `CONCURRENCY` if the server can handle more parallelism.

---

## Perf Iteration Cycle

```bash
# Step 1: baseline (same scenario, same language, before the change)
bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth
BASELINE=load-test-data/<run-id printed at the end>

# Step 2: make your change

# Step 3: run the same scenario again
bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth
FIXED=load-test-data/<new run-id>

# Step 4: compare — any metric that regressed >10% is flagged ⚠
bash load-test/reports/compare.sh "$BASELINE" "$FIXED"
```

---

## All Options

```
--lang   LANG        REQUIRED. rust-embedded | rust-wasm | go | typescript | python
--scenario NAME      REQUIRED. A file in load-test/scenarios/ (--list-scenarios shows them)
--list-scenarios     Print the scenarios and exit
--start-server       Build + start the servers the language needs, deploy its WASM app, stop on exit
                     (rust-embedded starts only its own actor server; WASM languages also start the
                     main PlexSpaces server). Without it the servers must already be running.
--no-auth            Run without JWT auth (servers started with PLEXSPACES_DISABLE_AUTH=1)
--port   PORT        Main server port (default: 8091)
--embedded-port P    Embedded actor port (default: 8092)
--mem-limit MB       Memory budget of the whole run (servers, k6, benchmark); default 8192
--cpus N             CPU budget of the whole run; default 8 (server N-2 threads, k6 2)
--no-footprint          Skip the short actor and mailbox footprint measurement that runs before every scenario
--allow-memory-pressure  Silence the warning shown when swap is already above 80%
--warm-count N       Pre-warmed actors per kind for the embedded actor (default: 10)
--concurrency N      Parallel workers for the Node.js capacity scripts
--profile            Capture a CPU flamegraph every --profile-interval seconds (max 4 per run)
--profile-interval N Seconds between flamegraph captures (default: 30)
--no-deploy          Skip WASM actor deployment
--max-wasm-instances N  Cap the virtual actor pool for WASM languages (default: 3)
--repeat N           Run the whole scenario N times (1 to 20, default 1) into rep-1 .. rep-N; the
                     report shows each metric's median and spread (see "Repeated runs")
```

`--start-server` deletes `~/plexspaces/apps` and `~/plexspaces/db/plexspaces.db*` before it starts
(so a run is not affected by earlier state). Do not run it while a node of your own uses that
directory. The cleanup follows `$HOME`, not the port, so run it with a scratch home:
`mkdir -p /tmp/lt-home && HOME=/tmp/lt-home CARGO_HOME=$HOME/.cargo RUSTUP_HOME=$HOME/.rustup bash load-test/k6/run.sh ...`
(set `CARGO_HOME`/`RUSTUP_HOME` from your real `$HOME` first, or the build cannot find its toolchain).

Operation, actor kinds, VUs, duration and handler work are set by the scenario, not by flags.

## Footprint and allocator check (outbox, event bus, tasks, mailbox control lane, jemalloc)

Run this once after `make build`/`make test` pass. `run.sh` rebuilds `perf_actor` and `actor_bench` on every run (cargo skips an up-to-date build), so you always measure current code. The main `plexspaces` server is only built when its binary is missing, so for step 4 delete it first: `rm -f target/release/plexspaces`.

| Step | Command (all take `--lang rust-embedded --start-server --no-auth` unless noted) | What to look at |
|------|---------|-----------------|
| 1. Smoke | `--scenario smoke` | No errors; baseline for the rest. |
| 2. Latency and throughput | `--scenario ask-regular`, then `--scenario tell-regular` | p50/p99 latency, req/s, CPU per request. |
| 3. Actor kinds | `--scenario actor-kinds` and `--scenario tell-kinds` | Cost of virtual, durable and durable-mailbox actors against regular. |
| 4. Compute versus coordination | `--scenario compute-vs-coordination` | How the share of compute grows with handler work. |
| 5. Cost of an actor, idempotency, outbox | `--scenario framework` (or `idempotency`, `outbox`) | Bytes per idle actor, tell/ask µs, dedup cost, outbox versus tell. |
| 6. Bytes per actor at scale | `--scenario actor-capacity` | Actors reached at the memory limit (target: a few hundred bytes of actor state, see "Performance Internals" in `docs/detailed-design.md`). |
| 7. WebSockets | `--scenario websockets` and `--scenario websockets-capacity` | Connections reached; RSS per connection. |
| 8. Allocator A/B, main server | `--lang go --scenario ask-regular` (WASM, so it needs the main server), note the run id; then `cargo build --release -p plexspaces-cli --no-default-features`, run again, and compare with `bash load-test/reports/compare.sh load-test-data/<jemalloc-run> load-test-data/<system-allocator-run>` | RSS and latency with jemalloc (default build) vs the system allocator. |

The jemalloc feature is in the `plexspaces` binary only (`crates/cli`); the embedded `perf_actor` keeps the system allocator; `actor_bench` (the `framework` step) uses jemalloc by default. Capacity scenarios intentionally push RSS to the limit and can take long.

---

## Output Directory Structure

Each run produces:

```
load-test-data/<run-id>/
├── lang-rust-embedded/
│   ├── server.log                Embedded actor stdout (RUST_LOG=info)
│   ├── metrics.csv               RSS/CPU/actor-count, one row per 5s
│   ├── snapshots/                Prometheus/metrics-table JSON per interval
│   │   └── snap_0001_....json
│   ├── kv_http_rust-embedded.log Full k6 output (raw k6 summary)
│   └── <label>.result.json       Per-run result the report reads (echo scenarios)
├── lang-rust-wasm/
│   ├── server.log
│   ├── metrics.csv
│   ├── snapshots/
│   └── kv_http_rust-wasm.log
├── lang-go/
│   └── ...
├── lang-typescript/
│   └── ...
└── lang-python/
    └── ...
```

---

## In-process framework benchmark (`framework`, `process-group`, `elastic-pool`, `shard-group` and the retired `idempotency`, `outbox` scenarios)

`actor_bench` (`apps/rust/embedded/actor_bench`) measures the framework with no HTTP in the way. `run.sh` rebuilds it, runs it from a scratch directory with its own temporary databases (it never touches `~/plexspaces`), and saves `bench.txt` and `bench.json` in the run directory; the report includes the tables.

| Section | Answers |
|---------|---------|
| `footprint` | RSS bytes per idle actor (1k, 10k, 50k actors), spawn rate and latency, CPU per spawn. |
| `tell` | Enqueue latency (p50..max, µs) and throughput for 1 and N senders; how often the mailbox was full. |
| `ask` | Full round-trip latency and throughput for 1 and N askers. |
| `idempotency` | Mailbox cost with deduplication off, on with unique keys, and on with duplicates (duplicates are dropped at enqueue). Idempotency is off by default and enabled per actor (`ActorConfig.mailbox.idempotency`). |
| `outbox` | Direct `tell` against the DB-backed outbox on the same node: enqueue latency and enqueue-to-handled latency. |
| `delivery` | Delivery matrix against a handwritten tokio-mpsc baseline: `tell`, `tell_reliable` on a local actor, payload sizes (64 B, 1 KiB, 16 KiB), mailbox capacity x ordering, the remote hop with a closed and an open circuit breaker, and outbox relay batch sizes. Opt-in; results and tuning in [docs/performance.md](../docs/performance.md). |
| `process-group` | Join 500 actors to a ProcessGroup and publish 100 messages to all; every delivery is checked. Opt-in (own scenario). |
| `elastic-pool` | Clients cycle checkout and checkin on a 10 to 200 worker pool; checkout latency under contention. Opt-in. |
| `shard-group` | 500 shards, 20 rounds of scatter-gather, all-reduce (SUM) and barrier; every answer is checked. Opt-in. |

**Allocator.** `actor_bench` is built with jemalloc by default, the allocator the server uses, so its
bytes-per-actor match production. The system allocator and an allocation-site profile are
build options (it is its own Cargo workspace, so build it by manifest path; output goes to the shared
`target/`):

```bash
M=load-test/apps/rust/embedded/actor_bench/Cargo.toml
cargo build --release --manifest-path $M                                          # jemalloc (default)
cargo build --release --manifest-path $M --no-default-features                    # system allocator
cargo build --release --manifest-path $M --no-default-features --features heap-profile   # dhat
target/release/actor_bench --sections footprint --actors 2000 --max-rss-mb 1024  # heap-profile: writes ./dhat-heap.json
```

`dhat-heap.json` opens in <https://nnethercote.github.io/dh_view/dh_view.html> and lists every
allocation site by bytes at peak. jemalloc's own profiler (`MALLOC_CONF=prof:true`) is Linux-only.
`--assert-bytes-per-actor N` makes the run exit non-zero when the marginal bytes per actor at the
largest footprint level exceed N, for use as a regression gate. `--max-rss-mb` stops spawning at
100 % of the value (checked every 1 000 spawns), so set it below the memory you can spare.

HTTP cannot set an idempotency key, so idempotency is measured in process only (the
`durable-mailbox` actor kind in `actor-kinds` shows the same feature through HTTP, with the
idempotency flag on).

If a local server fails at startup with `migration 8 was previously applied but has been modified`, the database under `~/plexspaces/db` predates the channel table change (migration 008 was edited in place before release); delete it once: `rm -f ~/plexspaces/db/plexspaces.db*`. `--start-server` wipes it for you.

---

## Reading a Report

`run.sh` writes and prints the report itself; to regenerate it from a run directory:

```bash
python3 -I load-test/reports/report.py load-test-data/<run-id>
```

It needs only `python3`. Sections: latency of one request (with accepted throughput, `rejected` = HTTP 429 when an actor's mailbox is full, and errors),
computation versus coordination, resource footprint (RSS, CPU, CPU time per request), the
in-process framework tables, capacity results and a server-log error count; see "What the
report shows" under Quick Start. `compare.sh` diffs two runs.

## Comparing Two Runs

```bash
bash load-test/reports/compare.sh \
  load-test-data/20260727-140000 \
  load-test-data/20260727-160000

# Stricter threshold:
bash load-test/reports/compare.sh ... --threshold 5
```

Compares p95 latency and RPS per scenario. Regression >10% (default) → `⚠ REGRESSION`. Improvements → `✓`. Exits with code 1 if any regressions (CI-friendly). Also prints RSS delta. Two single runs are marked `low-confidence`: one measurement of each cannot tell a change from noise.

### Repeated runs

```bash
bash load-test/k6/run.sh --lang rust-embedded --scenario smoke --start-server --no-auth --repeat 3
```

writes `load-test-data/<run-id>/rep-1 .. rep-3`, each a complete run directory with its own
`report.html`; the parent report lists, for every metric, the median, min, max and IQR across the
repetitions and marks a metric `noisy` when its IQR is above 10 % of its median. With 3 or more
repetitions on both sides `compare.sh` runs Welch's t-test per metric and reports a regression only
when the difference is significant (p < 0.05) **and** beyond `--threshold`, so noise alone cannot
fail a comparison. `python3 -I load-test/reports/stats.py --selftest` checks the statistics.

---

## Memory Watchdog

`monitoring/collect.sh` watches the load test every 5 seconds and stops it (k6, node capacity scripts, `actor_bench` and the server under test) when any budget is exceeded, writing the reason to `.oom_kill` in the run directory:

- **Memory:** combined RSS of the servers, k6 and the benchmark above `--mem-limit` (default 8 GB).
- **CPU:** combined CPU above `--cpus` cores (default 8) for three samples in a row. The server and k6 are also capped by thread count (server `N-2` worker threads, k6 `GOMAXPROCS=2`), so the budget holds even before the watchdog looks.
- **Machine swap:** swap in use grew by 1 GB or more (`SWAP_GROWTH_LIMIT_MB`) since the start **and** the load test itself holds at least 2 GB (`SWAP_KILL_MIN_RSS_MB`), so another program's swapping never aborts a harmless run.

Before starting, `run.sh` prints a warning when swap is already above 80% (timings may be noisy) but still runs; the watchdog kills the run only if the test itself holds memory while swap grows. `--allow-memory-pressure` silences the warning.

`run.sh` also stops every process it started (k6, node scripts, benchmark, profiler) on exit, Ctrl-C and `kill`. The footprint sweep stops spawning actors at 85% of the memory budget.

---

## Reading the Numbers

| Observation | Interpretation |
|-------------|---------------|
| rust-wasm slower than rust-embedded | Guest call and host-call marshalling. The per-message instance re-creation (wasmtime#8943 workaround) was removed on 2026-12-17; earlier 7–10× figures predate that and need re-measuring |
| go/typescript slower (earlier runs: 10–25×) | Language runtime inside the guest; re-measure after the persistent-store change |
| python slower (earlier runs: 40–50×) | Componentize-py interpreter inside the guest; re-measure after the persistent-store change |
| WASM reinstantiations = message count | Obsolete: actors no longer re-instantiate per message, and the `plexspaces_wasm_reinstantiation_*` metrics are gone |
| All WASM equally slow | WASM sandbox cost, not language |
| Memory flat under load | Healthy — no leak |
| Memory growing per request | Leak — check snapshots/ and flamegraph allocations |

---

## Viewing Flamegraphs

```bash
# macOS — open samply JSON at https://profiler.firefox.com (drag and drop)
ls load-test-data/*/flamegraph-*/cpu-profile-*.json

# Linux — open SVG in a browser
ls load-test-data/*/flamegraph-*/flamegraph-cpu-*.svg
```

Wide horizontal bars = hot code paths. Look for: unexpected allocators, lock contention, WASM interpreter, `prost` deserialization.

---

## Live Monitoring Dashboard

While a test is running, open a second terminal:

```bash
bash load-test/monitoring/monitor.sh --interval 5
```

Shows RSS/CPU for both servers, actor counts, all k6 processes, RSS trend, and watchdog status.

---

## Troubleshooting

**"JWT auth verification failed"**
```bash
# Disable auth entirely for local dev:
PLEXSPACES_DISABLE_AUTH=1 target/release/perf_actor 8092 &
bash load-test/k6/run.sh --no-auth ...
```

**"Stale actor registrations / 504 errors on WASM languages"**: `--start-server` wipes the DB automatically. If running manually, clean before restarting: `rm -f ~/plexspaces/db/plexspaces.db*`.

**"Memory watchdog fired immediately"**: Check for a stale server from a previous run: `pkill -f perf_actor && pkill -f "plexspaces start"`. Or change the limit: `--mem-limit 4096` (lower) or a larger value.

**"`LANG: en_US.UTF-8` in actor_capacity output"**: The Unix `LANG` locale env var shadows the k6 `-e LANG=rust-embedded` default when running k6 directly. Always pass `-e LANG=rust-embedded` explicitly when running actor_capacity.js or ws_connections.js by hand: `k6 run -e LANG=rust-embedded ...`. The `run.sh` script always passes `-e LANG=...` explicitly — this only affects direct k6 invocations.

**"k6 not found"**: `brew install k6` (macOS) or see [k6.io/docs/get-started/installation](https://k6.io/docs/get-started/installation/).

**"Flamegraph capture produces no output"**:
- macOS: `cargo install samply` (preferred) or use built-in `sample` (automatic fallback)
- Linux: `sudo apt install linux-tools-generic && cargo install inferno`

## Actor and mailbox footprint in every report

Before each scenario (except `kind: bench` scenarios such as `framework` and `actor-sweep`), `run.sh` runs `actor_bench` for the footprint section only: 1,000, 10,000 and 50,000 in-process actors, then 10,000 idle mailboxes and 50,000 queued messages, capped at a quarter of `--mem-limit`. The report's "Cost of an actor" section shows bytes per idle actor, per idle mailbox, per queued message and per actor without its mailbox. Pass `--no-footprint` to skip it.

## CI guards and baselines

CI (`.github/workflows/build.yml`, job `perf`) runs only cheap guards: the criterion `routing_bench` against a baseline saved on `main` (informational: criterion reports regressions but does not fail), and `actor_bench --sections footprint --actors 10000 --assert-bytes-per-actor 20000` (accepted: 16,260 B/actor, with headroom for runner noise). The k6 scenarios are not run in CI: their numbers only mean something on a dedicated machine.

`baselines/<os>-<arch>-<cpus>c-<mem>g.json` (read by `reports/check_baseline.py`) holds the accepted numbers for one machine class (not comparable across machines). Refresh it by hand after an accepted improvement.

## Verifying the performance work

Run these from the repo root, one at a time (each takes under 5 minutes). Stop any node of your own first: `--start-server` deletes `~/plexspaces/apps` and `~/plexspaces/db/plexspaces.db*` (see "Managed servers" above) and uses ports 8091 and 8092 by default.

```bash
# 1. Actor and mailbox cost, in-process (no server needed), checked against the committed baseline
bash load-test/k6/run.sh --lang rust-embedded --scenario framework
python3 -I load-test/reports/check_baseline.py "$(ls -dt load-test-data/2* | head -1)"   # exit 1 on a regression

# 2. Memory per WebSocket connection (the /ws admission caps are raised automatically for this scenario)
bash load-test/k6/run.sh --lang rust-embedded --scenario websockets-capacity --start-server --no-auth

# 3. HTTP ask and tell latency (add --repeat 3 for medians and a significance test)
bash load-test/k6/run.sh --lang rust-embedded --scenario smoke --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario ask-regular --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario tell-regular --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario actor-kinds --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario tell-kinds --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario compute-vs-coordination --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario websockets --start-server --no-auth
bash load-test/k6/run.sh --lang rust-embedded --scenario actor-capacity --start-server --no-auth

# 4. Group primitives, in-process (no server needed)
bash load-test/k6/run.sh --lang rust-embedded --scenario process-group
bash load-test/k6/run.sh --lang rust-embedded --scenario elastic-pool
bash load-test/k6/run.sh --lang rust-embedded --scenario shard-group

# 5. Retired but runnable: `framework` already includes both
bash load-test/k6/run.sh --lang rust-embedded --scenario idempotency
bash load-test/k6/run.sh --lang rust-embedded --scenario outbox

# 6. Footprint guard on its own (fails above 20,000 B/actor), registry lookups and the address index
cargo run --release --manifest-path load-test/apps/rust/embedded/actor_bench/Cargo.toml -- \
  --sections footprint --actors 10000 --assert-bytes-per-actor 20000
cargo bench -p plexspaces-services --bench routing_bench
cargo test -p plexspaces-actor --lib object_registry
```

Expected on the reference machine (`darwin-arm64-14c-36g`):

| Step | Result |
|---|---|
| 1 | `check_baseline.py` prints `ok` for six metrics, exit 0: ~16,260 B/actor (was 27,795), ~907 B per queued message, in-process ask p50 ~7 µs |
| 2 | ~16,200 connections open (client port limit), peak ~390 MB, ~22 KB per connection |
| 3 | `smoke` p50 ~230 µs, ~30k req/s; the other scenarios show no significant change against an earlier run of the same scenario (`compare.sh`, "Comparing runs") |
| 4 | process group ~270k deliveries/s; elastic pool ~430k checkout+checkin/s; shard group (500 shards) scatter-gather p50 ~1 ms, all-reduce ~2 ms, barrier ~1.1 ms, no assertion failure |
| 6 | ~16,260 B/actor, exit 0; 170 `object_registry` tests pass; `routing_bench` lookups in the hundreds of nanoseconds |

`check_baseline.py` compares to `baselines/<machine class>.json` (memory ±5 %, latency/throughput ±25 %); it only means something on the machine class that produced the baseline. After an accepted improvement, edit the baseline by hand (the file records the capture commands).

**Memory safety**: `run.sh` runs `monitoring/collect.sh` (kills the run above 8,192 MB, 8 CPUs or on swap growth; the capacity scenarios use their own `mem_limit_mb`). For anything outside `run.sh` (cargo-mutants, ad-hoc benches) wrap the command: `load-test/monitoring/guard.sh 3072 <command...>`.

**Not covered here**: the k6 HTTP scenarios other than `smoke` and `ask-regular` were never compared before and after the changes.

## Embedded Rust versus WASM (Rust, Python, Go, TypeScript)

One command runs the same request-reply scenario (`wasm-matrix`: ask on one actor at 1, 10 and 100
VUs, 20 s each) on every language and prints one table of throughput, p50/p99 latency, server RSS
and CPU per request at the VU step you choose.

**Where to run it.** Linux is the reference: macOS has no copy-on-write memory images and
overstates WASM memory about 2.7 times. The container below is the reproducible setup; a macOS or
Linux machine with the toolchains works too (use it for a smoke test, not for published numbers).

### Option 1: the reference container (Linux)

```bash
# From the repository root. The image holds Rust 1.95, Go, TinyGo, wasm-tools, k6, Node and componentize-py.
docker build -f load-test/Dockerfile.bench -t plexspaces-bench .
docker run --rm -it -v "$PWD":/work -v plex-bench-target:/work/target -w /work plexspaces-bench bash

# Inside the container:
load-test/scripts/wasm_vs_embedded.sh --vus 10
```

### Option 2: your machine

```bash
# 1. See what is missing (prints an install command for each missing tool), install it, repeat until clean.
load-test/scripts/check_toolchains.sh
#    Typical fixes:
#      rustup target add wasm32-wasip1
#      cargo install wasm-tools
#      brew install tinygo binaryen k6          (macOS)
#      npm install -g @bytecodealliance/jco @bytecodealliance/componentize-js
#      pip install componentize-py && pip install -e sdks/python

# 2. Run every language, or a subset.
load-test/scripts/wasm_vs_embedded.sh --vus 10
load-test/scripts/wasm_vs_embedded.sh --langs "rust-embedded rust-wasm" --vus 10
```

The script checks the tools first and stops with the full list of missing ones; it also stops
if a language's build or deploy fails (no report), so a table never silently omits a row.
`--vus` must be a step of the scenario (1, 10 or 100). Each run starts its own servers with a
scratch `HOME`, so your `~/plexspaces` state is never touched (`run.sh --start-server` wipes it).
Output: one directory per language under `load-test-data/<run-id>/`, each with its `report.md`.

```text
# => | language | req/s | p50 | p99 | RSS max | CPU per request |
```

### Everything in one command

`load-test/scripts/core_api_matrix.sh --vus 10` runs ask, tell, spawn and memory per actor and the embedded in-process benchmark, and prints all tables (about 10 minutes per language). Add `--langs "rust-embedded rust-wasm"` to limit it. `run.sh` builds the `plexspaces` server only when `target/release/plexspaces` is missing: delete it first after changing framework code, or you measure the old binary.

### Per actor: memory and spawn time (in-process, no HTTP)

```bash
WASM_FOOTPRINT_GUEST=rust   cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint
WASM_FOOTPRINT_GUEST=python cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint
# Any load-test guest (build it first with `bash load-test/build.sh go`, `typescript`, `python` or `rust-wasm`):
WASM_FOOTPRINT_MODULE=target/load-test/go/perf_actor/perf_actor.wasm WASM_FOOTPRINT_LABEL=go \
  cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint
```

Run this on Linux as well. See [WASM performance](../docs/wasm-performance.md) for the measured
numbers and what they mean.

### Troubleshooting

| Message | Fix |
|---------|-----|
| `Rust target wasm32-wasip1 not installed` | `rustup target add wasm32-wasip1` |
| `componentize-py` or `import plexspaces` fails | `pip install componentize-py && pip install -e sdks/python` (the Python build activates `$PLEXSPACES_VENV`, default `~/venv`, when it exists) |
| `--vus N is not a step of wasm-matrix` | use 1, 10 or 100, or edit `vus:` in `scenarios/wasm-matrix.yaml` |
| `run of <lang> produced no report` | read that language's build or deploy error just above it in the output |
