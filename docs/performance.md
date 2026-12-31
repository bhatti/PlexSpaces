# Delivery performance

What delivering a message costs against handwritten Rust, for embedders that must stay low in CPU and memory (for example an observability pipeline). Semantics: [message routing](message-routing.md#reliable-delivery-tell_reliable-and-the-outbox), [backpressure](detailed-design.md#mailbox). Other numbers: [WASM](wasm-performance.md), [load tests](../load-test/README.md).

## Method

`actor_bench --sections delivery` (`load-test/apps/rust/embedded/actor_bench/src/delivery.rs`). Each scenario runs a **handwritten** implementation first (the baseline: a bounded `tokio::mpsc` with a counting consumer task, or for the durable scenario the framework's SQLite channel used directly) and then the framework doing the same job in a few configurations. `x` is baseline msgs/s divided by case msgs/s. Rows are end to end: the handler saw every message. CPU is whole-process per message and shown only for runs of a second or more (`ps` granularity). One run, Apple M4 Max, release, jemalloc, scratch `HOME`, 2026-12-23; expect up to 15 % run-to-run noise.

## Results

Point to point, one sender, one consumer (`tell` against the handwritten queue is in the [parity section](#overhead-against-a-tokio-task-and-channel-actor_bench---sections-parity)):

| Payload | handwritten mpsc | `tell_reliable` (local) |
|---|---:|---:|
| 64 B | 4.23M/s | 697k/s (6.1x), 2.4 µs CPU |
| 1 KiB | 3.90M/s | 719k/s (5.4x) |
| 16 KiB | 2.02M/s | 620k/s (3.3x) |

Other shapes (64 B):

| Scenario | handwritten | actor |
|---|---:|---:|
| Fan-out, 1 sender to 8 consumers | 2.42M/s | 888k/s (2.7x), 4.2 µs CPU |
| Fan-in, 8 senders to 1 consumer | 3.54M/s | `BLOCK` 374k/s (9.5x), **9.4 µs CPU** |
| Queue of 16 (always full), one sender | `try_send` + yield 3.79M/s; `send().await` 3.81M/s | `BLOCK` 832k/s (4.6x), 1.3 µs CPU |
| Mailbox capacity 1024 / priority / 65 536 | 4.24M/s | 791k / 769k / 700k per s: capacity and ordering do not matter |
| Remote hop (in-process peer), calls/s | 7.30M/s direct service call | registry, circuit closed 2.56M/s; circuit open 2.39M/s, no connection attempt |

Batching, 1 M events of 160 B packed k to a message:

| k | handwritten events/s | `tell` events/s | `tell` vs handwritten |
|---:|---:|---:|---:|
| 1 | 4.3M | 0.75M | 5.7x |
| 10 | 39M | 7.7M | 5.0x |
| 100 | 190M | 64M | 3.0x |
| 1000 | 769M | 283M | 2.7x |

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

- **A fixed cost of about 1 µs latency and 2.4 µs CPU per message** sits on top of the handwritten queue: scope and visibility checks, per-actor task, metrics, request id. The ratio shrinks as payload grows because the copy dominates (3.0x at 160 KB).
- **Batching is the biggest lever.** Cost is per message, not per byte: 100 events per message gives about 85x the events/s of one per message, 1000 gives about 380x.
- **The outbox is storage-bound, not network- or relay-bound.** It runs at the speed of the handwritten SQLite loop, so the relay adds little; the 10 to 12k/s ceiling is the database (an insert and a claim per message, about 80 to 120 µs CPU). The relay acks a batch with one `Channel::ack_many` statement, which took it from 8.4k/s (147 µs CPU) to 10 to 12k/s (82 to 95 µs); the handwritten loop gains nothing from it because its producer's inserts dominate. The benchmark delivers to an actor on the same node, so a real remote hop adds network time on top, never less.
- **`BLOCK` is the better edge policy.** With one sender `ERROR` is about 20 % faster at a tiny queue (it spins) and `BLOCK` uses less CPU (2.4 vs 3.0 µs); with eight senders `BLOCK` halves CPU (12 vs 23 µs per message) because blocked senders sleep where `ERROR` senders spin on retry, at the price of a longer p99 (parked senders wait their turn).
- **`tell_reliable` on a local actor costs more than `tell`:** it takes the registry path (grant checks, map lookup, scope metrics) where an `ActorRef` goes straight to its mailbox. It never touches the outbox or breaker.
- **The registry plus circuit breaker add about 0.5 µs to a remote hop** (0.6 µs against 0.13 µs for the bare call; the breaker itself is an atomic load while no node has failed). With the circuit open a send to a dead peer fails in under 1 µs; without it each send waits up to the 5 s connect timeout.
- **Fan-in is the weakest shape (about 10x):** senders contend on the mailbox queue lock.

## Recommendations for applications

1. **Batch events inside messages** (tens to hundreds per message). Nothing else comes close.
2. **Use `tell`** for the hot path. Hold the `ActorRef` instead of looking an actor up per message.
3. **Set `BLOCK` on mailboxes that edge producers feed** (ingest, HTTP or WebSocket handlers, pipeline stages): the producer slows to the consumer's pace without retry loops. Keep the default `ERROR` between actors that send to each other (blocking there can deadlock a cycle) and wherever the caller can shed load.
4. **Use `tell_reliable_via_service` only** for remote targets where a node outage must not lose the message, at volumes far below the outbox ceiling. It is direct while the peer is healthy.
5. **Treat the outbox as a store,** not a delivery path: size it for outages, not for steady throughput, and bound it with `max_spill_messages` and `max_spill_age`.
6. **Keep mailbox idempotency off** unless duplicates are harmful.
7. **Prefer one consumer per hot stream** over many senders on one mailbox; shard by key instead.
8. **Forward an unchanged batch as received.** A hop shares the payload bytes (see [payload size](#payload-size---sections-payload)); the cost between pipeline stages is decoding and encoding the batch, so a stage that does not modify it should pass the message or its payload on without decoding it.

## Overhead against a tokio task and channel (`actor_bench --sections parity`)

Goal: millions of actors and connections at a cost close to hand-written tokio code, from one clean design. `parity` runs one handler behind a bounded queue (BLOCK) as four variants plus two baselines: a bare tokio task (`mpsc` + `oneshot`), `tokio+checks` (the same task plus what every delivery does by design: tenant and namespace comparison, a request id, received/ok counters, and for an ask a pending-ask table with a timeout), a regular actor, a virtual actor and a child of a one-for-one supervisor. `--sections stages` splits one tell into sender and receiver cost. Apple M-series, macOS, jemalloc, release build; compare runs from one machine only (the tokio baseline drifts about 20% between runs).

### Results

| | baseline | current |
|---|---|---|
| tell, 1 sender: rate (vs bare tokio, vs `tokio+checks`) | 0.65M/s (about 14x) | 0.87M/s (9.3x, 6x) |
| tell, 8 senders | 1.83M/s (11x) | 2.87M/s (7.2x) |
| ask, 1 asker: rate (vs bare tokio, vs `tokio+checks`) | 0.14-0.2M/s (about 29x) | 0.27M/s (18x, 7x) |
| ask CPU, 1 asker | 7.2 µs | 5.0 µs |
| allocations per ask | 80 | about 28 |
| tell, sender / receiver per message | 470 / 1,160 ns | 314 / 672 ns |
| bytes per spawned actor (regular / virtual / supervised) | 21 / 26 / 49 KB | 15.5 / 20.3 / 21.3 KB |
| RSS per actor at 50k actors | 16.3-17.8 KB | 13.7 KB |

The by-design work costs little: `tokio+checks` is 1.5x bare tokio on tell and 2.7x on ask. The rest of the gap is the framework's own per-message structure.

### What was changed, and why it is one design

- `ActorId` is one `Arc<str>` plus part offsets; an actor's request scope is built once; the registry looks up an actor without building a key; request and reply ids are one allocation; pending-ask tenant bookkeeping does not allocate per ask.
- The 400-byte `Message` was copied into every nested `async fn` future that took it by value (the biggest single cause). It now moves by `&mut` through the loop, the `ActorRef` tell chain and the registry send chain and is moved once where it is consumed; `Mailbox::send` and the registry `tell`/`ask` entry points return the one implementation future instead of wrapping it.
- A busy actor takes its backlog with a non-waiting dequeue (shutdown, then control, then data, the select's order) and builds the waiting futures only when the queue is empty; the loop keeps one waiter on the stopper's cancel signal.
- Handler and routing latency histograms are sampled (the first message, then 1 in 64); every counter stays exact. Idempotency stays opt-in.

### Benchmark-gated changes

Each was kept only if the stage moved beyond the run-to-run noise (about 3%) and the code did not get more complex.

| Change | Send ns | Receive ns | Kept |
|---|---|---|---|
| after sampled histograms and non-waiting dequeue | 425 | 728 | |
| loop passes `&mut Message` | 430 | 685 | yes |
| `ActorRef` tell chain passes `&mut Message` | 373 | 665 | yes |
| `Mailbox::send` returns the enqueue future | 315 | 660 | yes |
| registry `tell`/`ask` return the one implementation future | | | yes (ask, 1 worker: 3.8 to 3.0 µs) |
| facet count via `try_read` (measured on the `&mut Message` loop build, before the later rows) | 433 | 680 | no, noise |
| `ActorContext::send_reply` returns the delivery future | | | no, about 1% |
| drop the per-ask `tokio::time::timeout` | | | no: 3.8 to 3.2 µs, but nothing sweeps expired pending asks, so it needs a sweeper and imprecise timeouts |
| supervisor exit task boxes `handle_child_exit` (a supervised child no longer holds the ~15 KB restart future while idle) | | | yes: supervised 37.9 to 21.3 KB per child, regular unchanged at 15.5 KB |
| WebSocket session inbox boxes the request (`Delivery.request: Box<Request>`; slot 456 B to at most 64 B, guarded by a size test) | | | yes by construction (about 14 KB less first-block allocation per session); end-to-end s19 re-measure pending |
| `Box::pin` the cold `drain` call in the message loop (shrinks the loop future's largest await state) | | | no: bytes per regular actor 15.53 to 15.53 KB (3 runs each), the idle wait state, not `drain`, sets the size |
| tungstenite `read_buffer_size` (16 KiB, `ws_routes.rs`) | | | not changed: already a deliberate per-session bound (numbers in `docs/websocket.md`); lowering it needs a throughput measurement with real WebSocket load, which this round could not run |
| batch-drain receive loop | | | not built: the remaining receive cost is per message, which batching does not amortize |

### Footprint of an idle actor

Measured with `-Zprint-type-sizes` on the actor crate (release): the message-loop task cell is about 5.0 KB of the 15.5 KB. Its future is the largest await state of `drive` (4,080 B: `wait_for_work` 2,904 B, which holds `drain` 2,464 B or `handle_dequeued` 1,592 B plus a 400 B message), plus the 336 B loop state kept twice. The remaining bytes are the mailbox queue and channels, `ActorContext`, the registry entry, facets, metrics slots and allocator overhead. The `CAP=16` rise to 24.2 KB in the earlier sweep was measured with a different harness and is not reproduced by this one (15.5 KB at the default); it is not attributed.

The footprint is guarded: `actor_bench --sections parity --spawn-count 20000 --assert-spawn-bytes 24000` fails when a regular, virtual or supervised actor costs more than 24 KB (about 12% over today's worst, the virtual actor at 20.3 KB). Use 20,000 actors: with a few thousand the one-time costs inflate the per-actor figure (18 KB at 2,000).

Levers left, each a larger design change rather than a local fix: a loop future that does not carry the handling states (a split of `wait_for_work` that avoids moving the 400 B message twice), smaller `Message`, shared per-type state across actors.

### Passivated virtual actors (`--sections passivation`)

500 virtual actors of a registered type with a 1 s idle timeout; each is asked warm, a passivation pass stops them all, and each is asked again through the registry (the ask reactivates the actor).

| ask through the registry | p50 | p99 |
|---|---|---|
| first ever (activates) | 131 µs | 245 µs |
| warm | 11.8 µs | 15.8 µs |
| first after passivation (reactivates) | 145 µs | 231 µs |
| second after reactivation | 11.8 µs | 21.8 µs |

Reactivation costs about 130 µs once and the actor is then back on the warm path. A warm ask to a virtual actor through the registry (11.8 µs) is slower than an `ActorRef` ask to a regular actor (about 3.7 µs): the activation check and the registry route are on the path; this is the first thing to look at when virtual-actor ask latency matters.

### Cold activation with many active actors (`--sections activation`)

Each virtual actor of one type is asked once, in order, so every ask activates an actor while all earlier ones stay active (pool cap lifted). The table is the p50 of the last 100 activations. Apple M4 Max, release build, two runs before and three after.

| active actors of the type | before | after |
|---|---|---|
| 100 | 62-67 µs | 39-40 µs |
| 1,000 | 360 µs | 37-39 µs |
| 10,000 | 1.19-1.26 ms | 39-45 µs |

`evict_lru_if_needed` returns at once while the tracked count is below the pool limit, so activation cost is flat from 100 to 10,000 active actors. At the limit it makes one pass over the type's tracked entries, which carry their access stamp and whether eviction may stop them (read once at activation), borrows the ids, picks the oldest with `select_nth_unstable` and clones only the victims.

| Cold activation | p50 |
|---|---|
| below the limit (10,000 active) | 36-45 µs |
| at a full default pool of 10,000 (every ask also evicts), per-instance scan with metadata lookups | 750-1,040 µs |
| at a full pool of 10,000, single pass over tracked entries | 135-195 µs |

The at-limit row comes from `actor_bench --sections activation` (last 100 of 20,000 cold asks into a pool of 10,000, three runs each); it includes stopping the evicted actor. Size `max_pool_per_actor_type` above the working set to stay on the flat path.

### Durable facet cost per message (`--sections durable`)

The durability facet is driven directly (`before_method`, `after_method`) on a file SQLite journal, so the numbers are the journal's own cost. A heartbeat changes nothing; 8 writers each send 500 updates that mark themselves changed. Apple M4 Max, release build, three runs.

| `journal` mode | heartbeat p50 | heartbeat rows (2,000 sent) | concurrent updates/s |
|---|---|---|---|
| `all` | 109-113 µs | 4,000 | 8,600-8,700 |
| `on_change` | 0.2 µs | 0 | 9,200-10,100 |

`on_change` removes the whole journal cost of a message that changed nothing. An update in `on_change` mode is written as one batch (one transaction) instead of two appends, which is the 7-15% gain on updates.

Group commit was tried and not kept: one writer task that commits queued appends together raised concurrent updates by about 10% but made a lone append about 60% slower (110 µs to about 180 µs) because the append now crosses a channel and a task switch. The gain is below the cost of the added task and of the savepoint bookkeeping, and SQLite in WAL mode with `synchronous=NORMAL` does not fsync per commit, so batching saves little beyond the commit itself.

### Payload size (`--sections payload`)

An ask round trip to a local actor that echoes its payload, by payload size (p50, Apple M4 Max, release build):

| Payload | Round trip |
|---|---|
| 16 B | 11.6 µs |
| 4 KB | 11.5 µs |
| 64 KB | 11.9 µs |
| 1 MB | 26.0 µs |

The latency is flat up to 64 KB, so a local hop moves the payload without copying or re-encoding it. The 1 MB figure is the benchmark's own two copies (one to build each message, one in the echo). The per-event cost an application sees when it passes batches between stages comes from encoding and decoding the payload at each stage, which the framework cannot remove while `Message.payload` is opaque bytes. A stage that does not change the batch should forward the received payload unchanged instead of decoding and re-encoding it. A typed in-process envelope is tracked as a long-term item in `PROJECT_TRACKER.md`.

### Where the remaining time goes

Per tell: sender about 310 ns (checks, request id, mailbox lock and wake), receiver about 670 ns, against about 130 ns for the whole bare tokio hop. The receiver is many 20-60 ns pieces: metrics slot lookup, facet and behavior locks, the boxed handler call, the copy handed to the handler, the in-flight guard, the ack. An ask adds the timer, the pending-ask table, the temporary reply address, the reply send through the grant check, about 28 allocations and two task wakes.

### Recommendations for future work

Ordered by expected value for the millions-of-actors goal. Each must pass the same gate: a benchmark gain and no added special path.

1. **Smaller `Message` on the hot path.** Measured cause of the copy cost. Moving rarely used fields (`channel`, `reply_to`, `ttl`, `headers`, timestamp) behind one optional box in the proto shrinks every copy and queue slot (queued message 906 B today). Proto change plus SDK wire codecs.
2. **Handler API by reference.** `Actor::handle_message(&mut self, ctx, msg: Message)` forces one copy and one boxed future per message. A by-reference or owned-behavior handler removes both (about 150-250 ns per message) but breaks every actor, SDK and example; needs its own design review.
3. **Per-actor memory (millions of actors).** Per idle actor is 13.7 KB, of which the message-loop task future is about 6.7 KB: collapse the per-actor tasks and futures, box rarely used state, and size the loop future (`-Zprint-type-sizes`). Needs design approval (task structure).
4. **Ask timeouts without a timer per ask.** One shared timer wheel or sweeper with a documented tolerance would save about 15% per ask; the semantic change (timeout precision) must be an explicit decision.
5. **Reply path for temporary senders.** Resolve the pending ask without parsing the reply address twice and without the second registry lookup, keeping the tenant and grant checks; about 0.3-0.5 µs per ask.
6. **Metrics slot lookup and facet lock per message** are each 3-5%; fold into the structures above rather than as separate fast paths.
7. **WebSocket and connection scale.** Measure per-connection memory and message cost the same way (a bare tokio-tungstenite baseline and a `tokio+checks` baseline) before changing anything.

### WASM outbox scope lookup

Each WASM actor fetches its (tenant, namespace) outbox scope once and holds it; the registry keeps weak references, so a scope lives exactly as long as one of its actors and its learned AIMD limit is never reset while an actor runs. Reaching the scope of a dispatch or status call is one atomic read and an `Arc` clone. Criterion, `cargo bench -p plexspaces-wasm-runtime --bench outbox_scopes` (release, Apple M4 Max, 1,000 other scopes held):

| Path | Time |
|---|---|
| `held`: the actor's own scope (every call) | 3.9 ns |
| `registry`: a lookup by tenant and namespace (mutex, two hash lookups, weak upgrade) | 21.4 ns |
| `create_and_drop`: a scope's whole life, including the sweep of dead entries | 853 ns (mostly metric registration) |

### Actor role check on delivery (rbac facet)

The check sits at the top of `dispatch_local_message`: one atomic load, then the map and its lock only on a node that ever registered an `rbac` actor and only for a verified user call. Gate: `actor_bench --sections parity`, released binaries before and after, three alternating runs each. Tell and ask for `actor` and `virtual` at x1 and x8 differ by at most 3% in either direction between the two binaries (for example tell x1 actor 843k, 841k, 856k/s before against 846k, 868k, 853k/s after; ask x1 actor 268k, 249k, 254k/s before against 247k, 255k, 243k/s after), which is inside the run-to-run noise, so nothing was kept or reverted. The cost for an actor that does declare roles (a read lock and one hash lookup per user call) was not measured.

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
