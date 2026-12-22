# WASM Runtime Performance

What a WASM actor costs in memory, spawn time and message latency, how it was measured, and which optimizations were kept or dropped on evidence.
All numbers are measured on the dates and platforms shown; none are estimates. Related: [wasm-deployment](wasm-deployment.md), [polyglot](polyglot.md), [architecture](architecture.md).

## Contents

1. [How to measure](#1-how-to-measure)
2. [Key results](#2-key-results)
3. [History of the measurements](#3-history-of-the-measurements)
4. [Physical memory per actor (Linux)](#4-physical-memory-per-actor-linux)
5. [Core actor APIs across guests](#5-core-actor-apis-across-guests)
6. [Decisions and experiments not pursued](#6-decisions-and-experiments-not-pursued)

---

## 1. How to measure

| Goal | Command |
|---|---|
| Spawn latency, RSS per live actor, warm message p50 and p99 (real component path) | `cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint` (tune with `WASM_FOOTPRINT_ACTORS`, `WASM_FOOTPRINT_MESSAGES`; `WASM_FOOTPRINT_MODULE` for your own guest) |
| Core modules: compile, cache, instantiate, limits | `cargo bench -p plexspaces-wasm-runtime --bench wasm_benchmarks` |
| Capacity under load | `load-test/scenarios/actor-capacity.yaml`, `actor-kinds.yaml`, `max-actors.yaml` |
| Same `echo` operation across guests | `load-test/scripts/core_api_matrix.sh --langs "rust-embedded rust-wasm go typescript" --vus 10` |

Cautions:
- `wasm_footprint` drives the checked-in Rust calculator and Python dispatch fixtures through `WasmRuntime::instantiate` and `WasmInstance::handle_message`. RSS is read through `ps`, so it is the process total, not an allocator count.
- `run.sh --start-server` wipes `~/plexspaces` state; run it with a scratch `HOME`.
- `run.sh` builds `plexspaces` only when the binary is missing. Delete `target/release/plexspaces` before measuring after a framework change.

---

## 2. Key results

Linux, wasmtime 48.0.12 (2026-12-18), the reference platform for memory:

| Guest | Per actor (physical, cgroup) | Per actor (RSS) | Mean spawn | Message p50 |
|---|---|---|---|---|
| Rust | 79 KiB | 188 to 227 KiB | 0.1 ms | 50 us |
| Python | 1,179 KiB | 7,601 KiB | 0.9 ms | 34 us |

- 40,000 Rust actors ran in one process, spawned at 0.1 ms each with flat memory per actor.
- macOS overstates memory about 2.7 times: it has no copy-on-write module images, so every instance copies its data image. Take production numbers from Linux.
- The reports of 137 MB per Python actor and 3.5 ms per message were never reproduced.

---

## 3. History of the measurements

All rows: release build, harness `wasm_footprint`. Python is the dispatch fixture; Rust is the calculator.

### Baseline (2026-12-17, wasmtime 25.0.3, Apple laptop, 20 actors, 500 messages)

| Guest | First spawn | Mean spawn | RSS per actor | Msg p50 | Msg p99 |
|---|---|---|---|---|---|
| Rust | 0.7 ms | 0.1 ms | 214 KiB | 145 us | 167 us |
| Python | 4.0 ms | 3.0 ms | 20,946 KiB | 1,646 us | 2,038 us |

Python message latency was close to its spawn latency: the runtime re-instantiated the guest after every message.

### One Store per actor for its life (2026-12-17, same machine)

| Guest | Mean spawn | RSS per actor | Msg p50 | Msg p99 |
|---|---|---|---|---|
| Rust | 0.1 ms (was 0.1) | 208 KiB (was 214) | 56 us (was 145) | 72 us (was 167) |
| Python | 1.4 ms (was 3.0) | 20,946 KiB (was 20,946) | 67 us (was 1,646) | 87 us (was 2,038) |

- A message is now one guest call, not a new store plus (for Python) a new interpreter: latency fell 2.6 times for Rust and about 25 times for Python.
- Spawn halved for Python because `init()` no longer runs twice at birth.
- Memory per actor did not change: the interpreter image lives in the actor's linear memory.
- This was possible because wasmtime#8943 was a missing `post_return` in the reporter's code, closed as not a bug. The test `one_store_serves_consecutive_calls_and_keeps_guest_state` (`instance.rs`) pins that one store serves consecutive calls.

### wasmtime 25.0.3 to 45.0.3 (2026-12-17, macOS arm64)

| Guest | First spawn | Mean spawn | RSS per actor | Msg p50 | Msg p99 |
|---|---|---|---|---|---|
| Rust | 0.9 ms | 0.1 ms | 246 KiB | 49 us | 56 us |
| Python | 2.5 ms | 1.5 ms | 20,966 KiB | 31 us | 38 us |

The engine alone cut Python p50 from 67 to 31 us. Rust memory grew 208 to 246 KiB (+18 percent). The upgrade needed API changes only (async host traits, `HasSelf`, `p2::add_to_linker_async`); 376 wasm-runtime tests passed unchanged. The Python component declares 342 pages (21.4 MiB) of initial memory, which the measured 20.9 MiB per actor matches.

Same harness on Linux (arm64 container, rust:1.93, wasmtime 45.0.3, on-demand allocator):

| Guest | First spawn | Mean spawn | RSS per actor | Msg p50 | Msg p99 |
|---|---|---|---|---|---|
| Rust | 0.4 ms | 0.1 ms | 228 KiB | 50 us | 63 us |
| Python | 6.7 ms | 1.0 ms | 7,603 KiB | 33 us | 50 us |

Linux maps the data image copy-on-write (memfd), so Python costs 7.6 MiB instead of 20.9 MiB.

### wasmtime 45.0.3 to 48.0.12 (2026-12-18)

A security upgrade (47.x still had about 50 unpatched advisories; 48.0.11 is the first fully patched line). No regression, no gain.

| Platform | Guest | Mean spawn | RSS per actor | Msg p50 | Msg p99 |
|---|---|---|---|---|---|
| macOS arm64 | Rust | 0.1 ms | 249 KiB | 49 us | 57 us |
| macOS arm64 | Python | 1.5 ms | 20,980 KiB | 32 us | 38 us |
| Linux arm64 (rust:1.95) | Rust | 0.1 ms | 227 KiB | 50 us | 66 us |
| Linux arm64 (rust:1.95) | Python | 0.9 ms | 7,601 KiB | 34 us | 52 us |

**Fuel is version dependent.** Wasmtime 48 meters about 15 times more units than 25, and the Python guest's start-up costs 16 to 32 million units. Re-measure a tuned `max_fuel` after a runtime upgrade.

---

## 4. Physical memory per actor (Linux)

RSS counts a copy-on-write page again for every instance mapping it. The bench also reads the container cgroup's `memory.current` (delta over the spawned actors; one process, one module shared by all):

| Guest | Actors | RSS per actor | cgroup per actor |
|---|---|---|---|
| Rust | 5,000 | 188 KiB | 79 KiB |
| Python | 1,000 | 7,624 KiB | 1,179 KiB |

At scale: 40,000 Rust actors in one process, p50 message latency 47 to 50 us; 1,000 Python actors at 0.7 ms mean spawn. By this measure one million Rust actors is about 79 GB of actor state. `vm.max_map_count` was 262,144 in that VM; a host at the 65,530 default may need it raised before tens of thousands of actors per process (not tested).

---

## 5. Core actor APIs across guests

2026-12-20, macOS arm64, release build, 10 clients, one machine. The same `echo` operation on every guest. A laptop run: throughput is capped by the shared HTTP front end and load generator (about 30,000 req/s for all), so read the CPU and memory columns. Python was not run (no `componentize-py` there). Linux numbers above remain the reference for memory.

| Guest | Ask req/s | Ask p50 | Ask p99 | Tell req/s | Server RSS | CPU per ask |
|---|---|---|---|---|---|---|
| Rust, embedded | 29,817 | 234 us | 1.19 ms | 32,647 | 64 MB | 59 us |
| Rust, WASM | 30,365 | 229 us | 1.15 ms | 31,736 | 137 MB | 62 us |
| Go (TinyGo), WASM | 30,577 | 226 us | 1.29 ms | 31,726 | 245 MB | 79 us |
| TypeScript, WASM | 30,402 | 228 us | 1.14 ms | 31,753 | 1,135 MB | 105 us |

In process (200 actors, `wasm_footprint` with `WASM_FOOTPRINT_MODULE`):

| Guest | RSS per actor | Warm message p50 |
|---|---|---|
| Rust WASM | 164 KiB | 5 us |
| Go WASM | 1,233 KiB | 10 us |
| TypeScript WASM | 8,466 KiB | 27 us |
| Embedded Rust (`actor_bench`) | 16 KiB | ask 7 us, tell 1 us; spawn p50 21 us |

An earlier smoke run (Go 3,700 req/s, TypeScript 2.6 ms p50) used a stale server binary from before the one-Store change.

---

## 6. Decisions and experiments not pursued

| Date | Decision | Evidence |
|---|---|---|
| 2026-12-17 | Measure first; every optimization needs a before and after row here | owner direction |
| 2026-12-17 | One Store per actor for life; a trap crashes the actor and its supervisor restarts it; no per-message `get_state`/`set_state` | Python message 1,646 us to 67 us |
| 2026-12-17 | No wasmtime upgrade for #8943 (not a runtime bug); the version 48 upgrade followed for security | upstream issue closed as user error |
| 2026-12-18 | Memory experiments stop: Rust 79 KiB and Python 1.2 MiB physical per actor on Linux already meet the goal | measurements above |

Experiments considered and not pursued, each to be revisited only if a measurement shows a row above missing its target:

| Experiment | Why not |
|---|---|
| Split the Python footprint into guest heap and host state | The cgroup measurement already counts the shared copy-on-write image once |
| Pre-initialized module snapshot | Python spawn is 0.9 ms; the gain would not move a row |
| Pooling allocator with copy-on-write images | Caps concurrent actors per process at its slot count; the on-demand allocator ran 40,000 |
| Idle hibernation (drop an idle actor's Store) | Needs `get_state`/`set_state` hot again; no row shows a need |
