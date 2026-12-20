# WASM runtime performance

Purpose: record what a WASM actor costs (memory, spawn, message), how it is measured, and which
optimisations were kept or dropped on evidence. Related: [architecture](architecture.md),
[detailed design](detailed-design.md), [wasm-deployment](wasm-deployment.md).

## How to measure

- Component path (what real guests use): `cargo bench -p plexspaces-wasm-runtime --bench wasm_footprint`
  (`WASM_FOOTPRINT_ACTORS`, `WASM_FOOTPRINT_MESSAGES` tune it). Drives the checked-in Rust
  calculator and Python dispatch fixtures through `WasmRuntime::instantiate` and
  `WasmInstance::handle_message`; reports spawn latency, process RSS added per live actor, and warm
  message p50/p99. RSS is read through `ps`, so it is the process total, not an allocator count.
- Core modules (compile, cache, instantiate, limits): `cargo bench -p plexspaces-wasm-runtime --bench wasm_benchmarks`.
- Capacity under load: `load-test/scenarios/actor-capacity.yaml`, `actor-kinds.yaml`,
  `max-actors.yaml` (run with a scratch `HOME`; `run.sh --start-server` wipes `~/plexspaces` state).

## Baseline (2026-12-17, wasmtime 25.0.3, release build, Apple laptop, 20 actors, 500 messages)

| Guest | First spawn | Mean spawn | RSS per actor | Message p50 | Message p99 |
|---|---|---|---|---|---|
| Rust (calculator) | 0.7 ms | 0.1 ms | 214 KiB | 145 us | 167 us |
| Python (dispatch fixture) | 4.0 ms | 3.0 ms | 20,946 KiB | 1,646 us | 2,038 us |

Reading it:

- A Rust guest already costs ~0.2 MiB and 0.15 ms per message, but the framework target is a few
  hundred bytes to ~1 KiB, which a component instance cannot reach; the realistic goal is "tens of
  KiB, idle actors hibernated".
- The Python guest is ~100x a Rust guest in memory and ~11x in message latency. The interpreter
  image (not the framework) dominates.
- The earlier reports of 137 MB per Python actor and 3.5 ms per message were **not reproduced** by this
  harness (20.5 MiB and 1.6 ms). Likely differences: those runs used larger application guests
  and a loaded node; measure the real guest with the load-test scenarios before drawing
  conclusions from either number.
- Message latency of the Python guest was close to its spawn latency (1.6 ms vs 3.0 ms): the
  runtime re-instantiated the guest after every message. Removing that (section below) confirmed
  it was the cause.

## After: one Store per actor for its life (2026-12-17, same machine and harness)

| Guest | Mean spawn | RSS per actor | Message p50 | Message p99 |
|---|---|---|---|---|
| Rust (calculator) | 0.1 ms (was 0.1) | 208 KiB (was 214) | 56 us (was 145) | 72 us (was 167) |
| Python (dispatch fixture) | 1.4 ms (was 3.0) | 20,946 KiB (was 20,946) | 67 us (was 1,646) | 87 us (was 2,038) |

- Message latency fell 2.6x for Rust and ~25x for Python: a message is now one guest call, not a
  new store plus (for Python) a new interpreter. The Python message now costs about the same as the
  Rust one, which confirms the per-message cost was almost entirely the re-instantiation.
- Spawn halved for Python: `init()` used to run twice at birth (once, then again on the replacement
  instance).
- Memory per actor did **not** change: the interpreter image lives in the actor's linear memory
  for its whole life. This is the remaining cost, and the target of the next experiments below.
- Why this was possible: wasmtime#8943 ("cannot enter component instance") was a missing
  `post_return` in the reporter's code, closed as not a bug. Test
  `one_store_serves_consecutive_calls_and_keeps_guest_state` (`instance.rs`) pins that one store
  serves consecutive calls on wasmtime 25.0.3 and the guest keeps its state. No wasmtime upgrade
  was needed for this.

## After: wasmtime 25.0.3 to 45.0.3 (2026-12-17, macOS arm64, same harness, release build)

| Guest | First spawn | Mean spawn | RSS per actor | Message p50 | Message p99 |
|---|---|---|---|---|---|
| Rust (calculator) | 0.9 ms | 0.1 ms | 246 KiB | 49 us | 56 us |
| Python (dispatch fixture) | 2.5 ms | 1.5 ms | 20,966 KiB | 31 us | 38 us |

- Message latency improved again with the engine alone: Python p50 67 us -> 31 us, Rust 56 us -> 49 us.
  Spawn latency and per-actor memory are unchanged for Python; Rust grew 208 -> 246 KiB (+18%).
- The upgrade needed API work only: `bindgen!` takes `imports`/`exports: { default: async }`, host
  traits are native async (the `async_trait` attribute is gone from the generated-trait impls),
  `add_to_linker` takes a `HasSelf` data type, WASI is `p2::add_to_linker_async` with `WasiCtxView`,
  and `wasmtime::Error` is no longer `anyhow::Error`. 376 wasm-runtime tests pass unchanged.
- The Python component declares 342 pages of initial linear memory (21.4 MiB); the measured
  20.9 MiB per actor is that memory in full. On macOS wasmtime has no memfd, so a fresh instance
  copies its data image; copy-on-write memory images are a Linux feature. This laptop number is
  therefore an upper bound for production; the Linux measurement is the next section.

### Same harness on Linux (arm64 container, rust:1.93, wasmtime 45.0.3, on-demand allocator)

| Guest | First spawn | Mean spawn | RSS per actor | Message p50 | Message p99 |
|---|---|---|---|---|---|
| Rust (calculator) | 0.4 ms | 0.1 ms | 228 KiB | 50 us | 63 us |
| Python (dispatch fixture) | 6.7 ms | 1.0 ms | 7,603 KiB | 33 us | 50 us |

Linux maps the module's data image copy-on-write (memfd), so a Python actor costs 7.6 MiB, not the
20.9 MiB of the macOS run: **production numbers must come from Linux**; macOS overstates memory
2.7x. The remaining 7.6 MiB is the interpreter's touched, now-private pages.

## After: wasmtime 45.0.3 to 48.0.12 (2026-12-18, same harness)

Moved for security (47.x still had about 50 unpatched advisories; 48.0.11 is the first fully
patched line). No regression and no gain, as expected for a security bump.

| Platform | Guest | Mean spawn | RSS per actor | Msg p50 | Msg p99 |
|---|---|---|---|---|---|
| macOS arm64 | Rust | 0.1 ms | 249 KiB | 49 us | 57 us |
| macOS arm64 | Python | 1.5 ms | 20,980 KiB | 32 us | 38 us |
| Linux arm64 (rust:1.95) | Rust | 0.1 ms | 227 KiB | 50 us | 66 us |
| Linux arm64 (rust:1.95) | Python | 0.9 ms | 7,601 KiB | 34 us | 52 us |

### Physical cost per actor (Linux, container cgroup charge, each shared page counted once)

RSS counts a copy-on-write page again for every instance mapping it, so it overstates what the
machine pays. The bench now also reads the cgroup's `memory.current` (delta over the spawned
actors, one process, one module shared by all of them):

| Guest | Actors | RSS per actor | cgroup per actor |
|---|---|---|---|
| Rust | 5,000 | 188 KiB | **79 KiB** |
| Python | 1,000 | 7,624 KiB | **1,179 KiB** |

Scale: 40,000 Rust actors in one process spawned at 0.1 ms each with flat memory per actor
(188 KiB RSS) and p50 message latency 47 to 50 us; 1,000 Python actors at 0.7 ms mean spawn.
`vm.max_map_count` was 262,144 in that VM; a host at the 65,530 default needs it raised before
tens of thousands of actors per process (not tested).

Reading: the reported 137 MB per Python actor and 3.5 ms per message were never reproduced.
Today a Python actor costs about 1.2 MiB of physical memory and a message about 35 us; a Rust
actor about 79 KiB. One million Rust actors is about 79 GB of actor state by this measure.

## Experiments considered and not pursued

Owner decision 2026-12-18: the measured numbers (Rust 79 KiB, Python 1.2 MiB physical per actor
on Linux; 40,000 Rust actors in one process) already meet the goal, so the memory experiments
stop here. Each would be revisited only if a measurement shows a row above missing its target.

| Experiment | Why it is not pursued |
|---|---|
| Split the Python footprint into guest heap and host-side state | The cgroup measurement already shows the shared copy-on-write image is counted once (1.2 MiB physical versus 7.6 MiB RSS). |
| Pre-initialised module snapshot | Spawn is 0.9 ms for Python; the gain would not move a row. |
| Pooling allocator with copy-on-write images | It caps concurrent actors per process at its configured slot count; the on-demand allocator ran 40,000 actors. |
| Idle hibernation (drop an idle actor's Store) | Needs `get_state`/`set_state` hot again; no row shows a need. |

## Decisions log

| Date | Decision | Evidence |
|---|---|---|
| 2026-12-17 | Measure before designing; every optimisation needs a before/after row here | owner direction |
| 2026-12-17 | One Store per actor for life; a trap crashes the actor (supervisor restarts it); no per-message `get_state`/`set_state` | owner decision after the evidence above; Python message 1,646 us -> 67 us |
| 2026-12-17 | No wasmtime upgrade for #8943 (not a runtime bug); the wasmtime 48 upgrade for security followed (see the sections above) | upstream issue closed as user error |

## Core actor APIs across guests (2026-12-20, macOS arm64, release build, 10 clients, one machine)

Produced by `load-test/scripts/core_api_matrix.sh --langs "rust-embedded rust-wasm go typescript" --vus 10`. The same `echo` operation on every guest. A laptop run: throughput is capped by the shared HTTP front end and load generator (about 30,000 req/s for all), so read the CPU and memory columns. Python was not run (no `componentize-py` here). Linux numbers above remain the reference for memory.

| Guest | Ask req/s | Ask p50 | Ask p99 | Tell req/s | Server RSS | CPU per ask |
|---|---|---|---|---|---|---|
| Rust, embedded | 29,817 | 234 us | 1.19 ms | 32,647 | 64 MB | 59 us |
| Rust, WASM | 30,365 | 229 us | 1.15 ms | 31,736 | 137 MB | 62 us |
| Go (TinyGo), WASM | 30,577 | 226 us | 1.29 ms | 31,726 | 245 MB | 79 us |
| TypeScript, WASM | 30,402 | 228 us | 1.14 ms | 31,753 | 1,135 MB | 105 us |

In process (200 actors, `wasm_footprint` with `WASM_FOOTPRINT_MODULE`): Rust 164 KiB RSS per actor, warm message p50 5 us; Go 1,233 KiB, 10 us; TypeScript 8,466 KiB, 27 us. Embedded Rust (`actor_bench`): 16 KiB per actor, spawn p50 21 us, ask p50 7 us, tell p50 1 us.

An earlier smoke run showed Go at 3,700 req/s and TypeScript at 2.6 ms p50; it used a stale server binary from before the one-Store change (`run.sh` builds `plexspaces` only when the binary is missing). Delete `target/release/plexspaces` before measuring after a framework change.
