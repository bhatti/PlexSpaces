# Delivery performance

What delivering a message costs against handwritten Rust, for embedders that must stay low in CPU and memory (for example an observability pipeline). Semantics: [message routing](message-routing.md#reliable-delivery-tell_reliable-and-the-outbox), [backpressure](detailed-design.md#mailbox). Other numbers: [WASM](wasm-performance.md), [load tests](../load-test/README.md).

## Method

`actor_bench --sections delivery` (`load-test/apps/rust/embedded/actor_bench/src/delivery.rs`). Each scenario runs a **handwritten** implementation first (the baseline: a bounded `tokio::mpsc` with a counting consumer task, or for the durable scenario the framework's SQLite channel used directly) and then the framework doing the same job in a few configurations. `x` is baseline msgs/s divided by case msgs/s. Rows are end to end: the handler saw every message. CPU is whole-process per message and shown only for runs of a second or more (`ps` granularity). One run, Apple M4 Max, release, jemalloc, scratch `HOME`, 2026-12-23; expect up to 15 % run-to-run noise.

## Results

Point to point, one sender, one consumer (1 M messages, 200 k for 16 KiB):

| Payload | handwritten mpsc | `tell` | `tell_reliable` (local) |
|---|---:|---:|---:|
| 64 B | 4.12M/s | 651k/s (6.3x), 3.0 µs CPU | 458k/s (9.0x), 3.4 µs CPU |
| 1 KiB | 3.82M/s | 675k/s (5.7x) | 457k/s (8.4x) |
| 16 KiB | 2.02M/s | 525k/s (3.8x) | 420k/s (4.8x) |

Other shapes (64 B):

| Scenario | handwritten | actor |
|---|---:|---:|
| Fan-out, 1 sender to 8 consumers | 2.77M/s | 646k/s (4.3x), 4.7 µs CPU |
| Fan-in, 8 senders to 1 consumer | 3.70M/s | `ERROR` + retry 297k/s (12.5x), **23 µs CPU**; `BLOCK` 291k/s (12.7x), **12 µs CPU** |
| Queue of 16 (always full), one sender | `try_send` + yield 3.90M/s; `send().await` 3.87M/s | `ERROR` + retry 587k/s, 3.0 µs CPU; `BLOCK` 472k/s, 2.4 µs CPU |
| Mailbox capacity 1024 / priority / 65 536 | 4.04M/s | 638k / 620k / 594k per s: capacity and ordering do not matter |
| Remote hop (in-process peer), calls/s | 7.57M/s direct service call | registry, circuit closed 1.66M/s; circuit open 1.66M/s, no connection attempt |

Batching, 1 M events of 160 B packed k to a message:

| k | handwritten events/s | `tell` events/s | `tell` vs handwritten |
|---:|---:|---:|---:|
| 1 | 4.0M | 0.64M | 6.2x |
| 10 | 38M | 6.4M | 5.9x |
| 100 | 197M | 45M | 4.4x |
| 1000 | 667M | 219M | 3.0x |

Durable (20 k messages, 64 B):

| | msgs/s | CPU µs/msg |
|---|---:|---:|
| handwritten SQLite channel, receive 100, ack each | 10.6k | 114 |
| handwritten SQLite channel, receive 100, `ack_many` | 9.7k | 118 |
| outbox, relay batch 10 / 100 / 1000 | 7.3k to 10.1k / 10.7k to 12.1k / 10.0k to 11.3k (two runs) | 82 to 112 |

### WebSocket session (thin worker and Rust client)

`cargo bench -p plexspaces-ws-session` (`crates/ws-session/benches/session.rs`): asks answered by a loopback leader over one real WebSocket session, a 4-thread tokio runtime, many askers at once. One run, Apple M4 Max, 2026-12-23; the loopback has no network latency, so these are the ceiling of the session code, not of a WAN link.

| Askers at once | 64 B payload | 4 KiB payload |
|---:|---:|---:|
| 1 | 51k asks/s (about 20 µs each) | 44k/s |
| 8 | 191k/s | 157k/s |
| 64 | 471k/s | 203k/s |

The correlation map every ask takes twice (`WsPendingAsks`, 16 shards by request id, no per-node list on the hot path) does 6.2M register+resolve/s on one thread, 10.2M/s with 4 threads and 5.1M/s with 16 (more threads than cores). With the earlier single lock and a per-node list it did 5.2M, 1.5M and 2.1M: four threads were slower than one, so the lock was split. An ask costs 2 to 5 µs in all, so the map is not the limit.

## What the numbers say

- **A fixed cost of about 1 µs latency and 2.5 µs CPU per message** sits on top of the handwritten queue: scope and visibility checks, per-actor task, metrics, request id. The ratio shrinks as payload grows because the copy dominates (3.0x at 160 KB).
- **Batching is the biggest lever.** Cost is per message, not per byte: 100 events per message gives 70x the events/s of one per message, 1000 gives 340x.
- **The outbox is storage-bound, not network- or relay-bound.** It runs at the speed of the handwritten SQLite loop, so the relay adds little; the 10 to 12k/s ceiling is the database (an insert and a claim per message, about 80 to 120 µs CPU). The relay acks a batch with one `Channel::ack_many` statement, which took it from 8.4k/s (147 µs CPU) to 10 to 12k/s (82 to 95 µs); the handwritten loop gains nothing from it because its producer's inserts dominate. The benchmark delivers to an actor on the same node, so a real remote hop adds network time on top, never less.
- **`BLOCK` is the better edge policy.** With one sender `ERROR` is about 20 % faster at a tiny queue (it spins) and `BLOCK` uses less CPU (2.4 vs 3.0 µs); with eight senders `BLOCK` halves CPU (12 vs 23 µs per message) because blocked senders sleep where `ERROR` senders spin on retry, at the price of a longer p99 (parked senders wait their turn).
- **`tell_reliable` on a local actor costs about 1.8 µs more than `tell`:** it takes the registry path (key build, map lookup) where an `ActorRef` goes straight to its mailbox. It never touches the outbox or breaker.
- **The registry plus circuit breaker add about 0.5 µs to a remote hop** (0.6 µs against 0.13 µs for the bare call; the breaker itself is an atomic load while no node has failed). With the circuit open a send to a dead peer fails in under 1 µs; without it each send waits up to the 5 s connect timeout.
- **Fan-in is the weakest shape (12x):** senders contend on the mailbox queue lock.

## Recommendations for applications

1. **Batch events inside messages** (tens to hundreds per message). Nothing else comes close.
2. **Use `tell`** for the hot path. Hold the `ActorRef` instead of looking an actor up per message.
3. **Set `BLOCK` on mailboxes that edge producers feed** (ingest, HTTP or WebSocket handlers, pipeline stages): the producer slows to the consumer's pace without retry loops. Keep the default `ERROR` between actors that send to each other (blocking there can deadlock a cycle) and wherever the caller can shed load.
4. **Use `tell_reliable_via_service` only** for remote targets where a node outage must not lose the message, at volumes far below the outbox ceiling. It is direct while the peer is healthy.
5. **Treat the outbox as a store,** not a delivery path: size it for outages, not for steady throughput, and bound it with `max_spill_messages` and `max_spill_age`.
6. **Keep mailbox idempotency off** unless duplicates are harmful.
7. **Prefer one consumer per hot stream** over many senders on one mailbox; shard by key instead.

## Remaining overhead (structural, not done)

A std mutex shared by producer and consumer on the mailbox queue; clock reads per message (expensive on macOS); per-message request-id formatting; on the registry path seven string allocations per `ScopedActorKey` plus SipHash. Candidates: `Arc<str>` identity fields, a faster hasher for the actor map, `VecDeque` for FIFO mailboxes.

## Running every benchmark

Numbers depend on the machine; compare only runs from one machine, one at a time, with nothing else busy. Use a release profile for `actor_bench` and the load tests; criterion builds its own optimized profile. Run one cargo job at a time (`CARGO_BUILD_JOBS=3`) and never in parallel with a build.

| What | Where | Command |
|---|---|---|
| Delivery vs handwritten Rust (this page) | `actor_bench --sections delivery` | see below |
| Per-actor memory, tell, ask, idempotency, outbox | `actor_bench` (default sections: `footprint,tell,ask,idempotency,outbox`) | see below |
| Process group, elastic pool, shard group | `actor_bench --sections process-group,elastic-pool,shard-group` (gRPC-only primitives, measured in-process, not in the default list) | see below |
| WebSocket session: ask correlation, session asks | `crates/ws-session/benches/session.rs` (criterion) | `cargo bench -p plexspaces-ws-session` |
| Actor-service routing | `crates/services/benches/routing_bench.rs` (criterion) | `cargo bench -p plexspaces-services --bench routing_bench` |
| Key-value store | `crates/keyvalue/benches/keyvalue_benchmarks.rs` (criterion, needs `sql-backend`) | `cargo bench -p plexspaces-keyvalue --features sql-backend --bench keyvalue_benchmarks` |
| WASM runtime: calls, footprint | `crates/wasm-runtime/benches/{wasm_benchmarks,wasm_footprint}.rs` | `cargo bench -p plexspaces-wasm-runtime --bench wasm_benchmarks` (and `--bench wasm_footprint`); numbers in [wasm-performance](wasm-performance.md) |
| Wall-clock budget tests (`bench_*`, `#[ignore = "benchmark"]`) in `plexspaces-actor`, `plexspaces-node`, `plexspaces-services` | `crates/*/tests/performance_tests.rs`, `routing_latency_tests.rs` | `make test-bench` (all) or `make test-bench PACKAGE=plexspaces-actor`; one at a time, never part of `make test` ([testing](testing.md#tests-that-need-external-services-and-benchmarks)) |
| HTTP, gRPC and WebSocket load, actor capacity, memory at scale | `load-test/` (k6 scenarios and `actor_bench` scenarios) | `load-test/README.md` |

`make bench` runs `cargo bench --workspace`, which is every criterion bench above at once and takes long; run the one you need. To filter inside a criterion bench, pass the group name after `--`, for example `cargo bench -p plexspaces-ws-session -- pending_asks`. Criterion keeps the previous run in `target/criterion` and prints the change against it, so run the bench once before a change and once after.

`actor_bench` runs against a scratch `HOME` because a node started by it creates its state there:

```bash
cargo build --release --manifest-path load-test/apps/rust/embedded/actor_bench/Cargo.toml
H=$(mktemp -d); mkdir $H/run; cd $H/run
HOME=$H PLEXSPACES_DISABLE_AUTH=1 <repo>/target/release/actor_bench --sections delivery --out delivery.json
# other sections: --sections footprint,tell,ask   or   --sections process-group,elastic-pool,shard-group
```

The idle memory of a thin worker (the other number in [websocket](websocket.md#a-node-behind-a-firewall-the-gateway)) is measured by starting a release `plexspaces` with a `thin_worker` release config under a scratch `HOME` and reading `ps -o rss=` and, on macOS, `vmmap -summary <pid>` ("Physical footprint").

Not measured: a real two-node hop (the remote cases use an in-process peer, so they cover the registry and breaker only) and durable mailboxes.
