// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// actor_bench: in-process cost of the actor framework, without HTTP or JSON in the way.
//
// Sections (choose with `--sections footprint,tell,ask,idempotency,outbox`; default all):
//   footprint    bytes of RSS and microseconds of spawn time per actor
//   tell         enqueue latency of tell and time until the handler ran, 1 and N senders
//   ask          round-trip latency of ask, 1 and N concurrent askers
//   idempotency  mailbox enqueue/dequeue with deduplication off, on (unique keys) and on
//                (every message a duplicate)
//   outbox       tell latency vs outbox enqueue latency and enqueue-to-handled latency
//   parity       actor vs a hand-written tokio actor (BLOCK queue): spawn, tell, ask for regular,
//                virtual and supervised actors, allocations per operation with `--features count-allocs`
//                (opt-in: not part of the default list)
//                `--assert-spawn-bytes N` fails when a framework variant costs more than N bytes per
//                spawned actor (use `--spawn-count 20000`: small counts inflate the figure)
//   passivation  (opt-in) first ask after passivation vs warm ask for virtual actors
//   activation   (opt-in) cold ask latency with 100 / 1,000 / 10,000 actors of one type active
//   footprint-passive (opt-in) RSS and heap per lazy virtual actor spawned with `--spawn-count N`;
//                `--no-default-features --features heap-profile` adds per-site bytes (dhat-heap.json)
//   payload      (opt-in) ask round trip at 16 B to 1 MB payloads: shows the hop does not copy the payload
//   durable      (opt-in) durability facet per-message cost on a file SQLite journal: journal all vs on_change
//   stages       (opt-in) the tell split into sender and receiver ns per message, repeated, to gate
//                one change at a time
//   process-group, elastic-pool, shard-group   group primitives (gRPC-only, so measured in-process;
//                opt-in: not part of the default list)
//
// Output: a table on stdout and, with `--out FILE`, the same numbers as JSON (read by
// load-test/reports/report.py). Every number is measured on this process: latencies with
// `Instant`, memory from the process RSS (`ps`), CPU from the process CPU time (`ps`).

use async_trait::async_trait;
use plexspaces_actor::{Actor, ActorContext, ActorRefError, BehaviorError, BehaviorType, ServiceLocator as _};
use plexspaces_channel::mailbox::{create_idempotency_store, mailbox_config_default, Mailbox};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::common::v1::{IdempotencyConfig, Message};
use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, BarrierShardGroupRequest, CollectiveReduction, CreateShardGroupRequest,
    DataParallelConfig, ScatterGatherRequest,
};
use plexspaces_proto::pool::v1::{ActorConfig as PoolActorConfig, PoolConfig};
use plexspaces_proto::node::v1::{OutboxRuntimeConfig, ReleaseSpec, RuntimeConfig};
use plexspaces_sdk::{spawn_with_facets, ActorRef, RequestContext, RequestContextExt};
use plexspaces_service_traits::{ActorId, ProcessGroupService};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

#[cfg(all(feature = "jemalloc", feature = "heap-profile"))]
compile_error!("features `jemalloc` and `heap-profile` are exclusive: build with --no-default-features --features heap-profile");

/// Process-wide allocator, the same as production (see the `jemalloc` feature in Cargo.toml).
#[cfg(all(feature = "jemalloc", not(feature = "count-allocs"), not(target_env = "msvc")))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// The production allocator behind an allocation counter (`count-allocs`: one relaxed atomic add
/// per allocation, so timing runs leave it off).
#[cfg(all(feature = "jemalloc", feature = "count-allocs", not(target_env = "msvc")))]
#[global_allocator]
static GLOBAL: counting::Counting<tikv_jemallocator::Jemalloc> = counting::Counting(tikv_jemallocator::Jemalloc);

#[cfg(feature = "count-allocs")]
mod counting {
    use std::alloc::{GlobalAlloc, Layout};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub(crate) static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

    pub(crate) struct Counting<A>(pub(crate) A);

    // SAFETY: every call is forwarded unchanged to the wrapped allocator `A`.
    unsafe impl<A: GlobalAlloc> GlobalAlloc for Counting<A> {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            self.0.alloc(layout)
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            self.0.alloc_zeroed(layout)
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            self.0.dealloc(ptr, layout)
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            self.0.realloc(ptr, layout, new_size)
        }
    }
}

/// Allocations made by this process so far; 0 unless built with `count-allocs`.
#[cfg(feature = "count-allocs")]
fn allocations() -> u64 {
    counting::ALLOCATIONS.load(Ordering::Relaxed)
}

#[cfg(not(feature = "count-allocs"))]
fn allocations() -> u64 {
    0
}

/// Allocation-site profile (`dhat-heap.json`), written when the profiler drops at the end of main.
#[cfg(feature = "heap-profile")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

mod parity;
mod durable;
mod passivation;

const TENANT: &str = "bench";
const NAMESPACE: &str = "bench";
/// Node id of the outbox section: the outbox delivers to the node it is enqueued for.
const OUTBOX_NODE: &str = "bench-outbox-node";
/// Upper bound for an event that has already happened; only reached when it was lost.
const WAIT: Duration = Duration::from_secs(30);

// ─── measurement helpers ─────────────────────────────────────────────────────

/// Latency samples in nanoseconds.
#[derive(Default)]
struct Samples(Vec<u64>);

impl Samples {
    fn add(&mut self, d: Duration) {
        self.0.push(d.as_nanos() as u64);
    }

    fn summary(&mut self) -> Value {
        self.0.sort_unstable();
        let n = self.0.len();
        if n == 0 {
            return json!({ "count": 0 });
        }
        let at = |q: f64| self.0[(((n - 1) as f64) * q).round() as usize] as f64 / 1000.0;
        let mean = self.0.iter().sum::<u64>() as f64 / n as f64 / 1000.0;
        json!({
            "count": n, "min_us": self.0[0] as f64 / 1000.0, "mean_us": mean,
            "p50_us": at(0.50), "p90_us": at(0.90), "p99_us": at(0.99), "p999_us": at(0.999),
            "max_us": self.0[n - 1] as f64 / 1000.0,
        })
    }
}

fn ps(field: &str) -> String {
    let out = std::process::Command::new("ps")
        .args(["-o", &format!("{field}="), "-p", &std::process::id().to_string()])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Resident memory of this process in bytes.
fn rss_bytes() -> u64 {
    ps("rss").parse::<u64>().unwrap_or(0) * 1024
}

/// CPU time of this process in seconds (`[[dd-]hh:]mm:ss[.cc]`).
fn cpu_secs() -> f64 {
    let text = ps("time");
    let (days, rest) = text.split_once('-').map_or((0.0, text.as_str()), |(d, r)| (d.parse().unwrap_or(0.0), r));
    days * 86_400.0 + rest.split(':').fold(0.0, |acc, part| acc * 60.0 + part.parse::<f64>().unwrap_or(0.0))
}

/// Runs `body`, returning its result with the wall seconds and CPU seconds it took.
async fn timed<T>(body: impl std::future::Future<Output = T>) -> (T, f64, f64) {
    let (cpu0, t0) = (cpu_secs(), Instant::now());
    let out = body.await;
    (out, t0.elapsed().as_secs_f64(), (cpu_secs() - cpu0).max(0.0))
}

fn rate(count: usize, secs: f64) -> f64 {
    if secs > 0.0 { count as f64 / secs } else { 0.0 }
}

// ─── the actor ───────────────────────────────────────────────────────────────

/// State shared by the actors of one section: how many messages were handled, and the delay of
/// those that carry their send time in the payload.
struct Shared {
    handled: AtomicU64,
    target: AtomicU64,
    done: Notify,
    origin: Instant,
    delays: Mutex<Samples>,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            handled: AtomicU64::new(0),
            target: AtomicU64::new(u64::MAX),
            done: Notify::new(),
            origin: Instant::now(),
            delays: Mutex::new(Samples::default()),
        })
    }

    /// Expects `n` more handled messages; resolves once they were.
    fn expect(&self, n: u64) {
        self.target.store(self.handled.load(Ordering::SeqCst) + n, Ordering::SeqCst);
    }

    /// Records one handled message and wakes the waiter once the expected count is reached.
    fn count_handled(&self) {
        let handled = self.handled.fetch_add(1, Ordering::SeqCst) + 1;
        if handled >= self.target.load(Ordering::SeqCst) {
            self.done.notify_one();
        }
    }

    async fn all_handled(&self) {
        let wait = async {
            while self.handled.load(Ordering::SeqCst) < self.target.load(Ordering::SeqCst) {
                self.done.notified().await;
            }
        };
        if tokio::time::timeout(WAIT, wait).await.is_err() {
            panic!(
                "messages were lost: {} of {} handled",
                self.handled.load(Ordering::SeqCst),
                self.target.load(Ordering::SeqCst)
            );
        }
    }
}

/// Counts what it receives and replies to asks. Its own state is one pointer, so a measured
/// footprint is the framework's.
struct BenchActor {
    shared: Arc<Shared>,
}

#[async_trait]
impl Actor for BenchActor {
    async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
        if let Some(sent) = msg.payload.get(..8).and_then(|b| <[u8; 8]>::try_from(b).ok()) {
            let sent = u64::from_le_bytes(sent);
            if sent != 0 {
                let now = self.shared.origin.elapsed().as_nanos() as u64;
                self.shared.delays.lock().expect("delays").add(Duration::from_nanos(now.saturating_sub(sent)));
            }
        }
        if !msg.sender_id.is_empty() {
            let from = ActorId::from_canonical(&msg.receiver_id)
                .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
            let reply = Message { payload: msg.payload.clone(), ..Default::default() };
            ctx.send_reply(Some(msg.correlation_id.as_str()), &msg.sender_id, from, reply)
                .await
                .map_err(|e| BehaviorError::ProcessingError(e.to_string()))?;
        }
        self.shared.count_handled();
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::Custom("Bench".to_string())
    }
}

fn message(payload: Vec<u8>) -> Message {
    Message { id: ulid::Ulid::new().to_string(), payload, ..Default::default() }
}

fn ctx() -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string())
}

// ─── options ─────────────────────────────────────────────────────────────────

struct Options {
    sections: Vec<String>,
    messages: usize,
    concurrency: usize,
    actors: Vec<usize>,
    max_rss_mb: f64,
    out: Option<String>,
    port: u16,
    /// Exit non-zero when the marginal bytes per actor at the largest level exceed this.
    assert_bytes_per_actor: Option<f64>,
    /// Actors created per variant by the parity section.
    spawn_count: usize,
    /// Exit non-zero when the regular actor's single-asker ask allocates more than this (parity
    /// section; needs `--features count-allocs`).
    assert_allocs_per_ask: Option<f64>,
    /// Exit non-zero when any framework actor variant (regular, virtual, supervised) costs more
    /// bytes per spawned actor than this (parity section).
    assert_spawn_bytes: Option<f64>,
}

fn parse_args() -> Options {
    let mut o = Options {
        sections: ["footprint", "tell", "ask", "idempotency", "outbox"].map(String::from).to_vec(),
        messages: 200_000,
        concurrency: 8,
        actors: vec![1_000, 10_000, 50_000],
        max_rss_mb: 4096.0,
        out: None,
        port: 8095,
        assert_bytes_per_actor: None,
        assert_spawn_bytes: None,
        spawn_count: 10_000,
        assert_allocs_per_ask: None,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let value = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--sections" => o.sections = value.split(',').map(String::from).collect(),
            "--messages" => o.messages = value.parse().expect("--messages N"),
            "--concurrency" => o.concurrency = value.parse().expect("--concurrency N"),
            "--actors" => o.actors = value.split(',').map(|v| v.parse().expect("--actors N,N")).collect(),
            "--max-rss-mb" => o.max_rss_mb = value.parse().expect("--max-rss-mb N"),
            "--out" => o.out = Some(value),
            "--port" => o.port = value.parse().expect("--port N"),
            "--assert-spawn-bytes" => {
                o.assert_spawn_bytes = Some(value.parse().expect("--assert-spawn-bytes N"))
            }
            "--assert-bytes-per-actor" => {
                o.assert_bytes_per_actor = Some(value.parse().expect("--assert-bytes-per-actor N"))
            }
            "--spawn-count" => o.spawn_count = value.parse().expect("--spawn-count N"),
            "--assert-allocs-per-ask" => {
                o.assert_allocs_per_ask = Some(value.parse().expect("--assert-allocs-per-ask N"))
            }
            other => panic!("unknown argument {other}"),
        }
        i += 2;
    }
    o
}

// ─── sections ────────────────────────────────────────────────────────────────

type Node = Arc<plexspaces_node::Node>;

async fn spawn(node: &Node, name: &str, shared: &Arc<Shared>) -> ActorRef {
    spawn_with_facets(&ctx(), node.service_locator(), name.to_string(), NAMESPACE, BenchActor { shared: shared.clone() }, vec![])
        .await
        .unwrap_or_else(|e| panic!("spawn {name}: {e}"))
}

/// Memory and time per actor, plus the ask latency of a sample of the live actors at each level
/// (does latency degrade as the actor count grows?). Actors are kept alive until the section
/// ends. Spawning stops early when the process RSS reaches `max_rss_mb`, so a sweep toward
/// millions of actors can never exhaust the machine: the level that was reached is reported
/// with `stopped_at_memory_limit`.

async fn footprint(node: &Node, sizes: &[usize], max_rss_mb: f64) -> Value {
    let shared = Shared::new();
    let mut live: Vec<ActorRef> = Vec::new();
    let mut rows = Vec::new();
    for &target in sizes {
        let (rss0, spawned_before) = (rss_bytes(), live.len());
        let mut spawn_time = Samples::default();
        let mut stopped = false;
        let ((), wall, cpu) = timed(async {
            while live.len() < target {
                if live.len() % 1000 == 0 && rss_bytes() as f64 / 1_048_576.0 >= max_rss_mb {
                    stopped = true;
                    break;
                }
                let t = Instant::now();
                let actor = spawn(node, &format!("fp-{}", live.len()), &shared).await;
                spawn_time.add(t.elapsed());
                live.push(actor);
            }
        })
        .await;
        let added = live.len() - spawned_before;
        if added == 0 {
            // The previous level already used the budget: nothing new to measure.
            break;
        }
        let rss1 = rss_bytes();
        // Ask a spread of the live actors; the stride visits old and new actors alike.
        let mut ask_time = Samples::default();
        for i in 0..2_000.min(live.len()) {
            let actor = &live[i * live.len() / 2_000.min(live.len())];
            let t = Instant::now();
            actor.ask(&ctx(), message(vec![0; 16]), Duration::from_secs(30)).await.expect("ask");
            ask_time.add(t.elapsed());
        }
        rows.push(json!({
            "actors": live.len(), "added": added,
            "rss_mb": rss1 as f64 / 1_048_576.0,
            "bytes_per_actor": (rss1.saturating_sub(rss0)) as f64 / added.max(1) as f64,
            "spawn_per_sec": rate(added, wall), "spawn_cpu_us_per_actor": cpu * 1e6 / added.max(1) as f64,
            "spawn_latency": spawn_time.summary(), "ask_latency": ask_time.summary(),
            "stopped_at_memory_limit": stopped,
        }));
        if stopped {
            break;
        }
    }
    json!({ "levels": rows, "mailbox": mailbox_footprint().await })
}

/// Memory of the mailbox alone, apart from the actor around it: RSS growth per idle mailbox
/// (created empty, kept alive) and per message waiting in a mailbox (16-byte payload).
async fn mailbox_footprint() -> Value {
    const IDLE: usize = 10_000;
    const QUEUED: usize = 50_000;
    let new_mailbox = |name: String, capacity: u32| async move {
        let store = create_idempotency_store(Some(&IdempotencyConfig::default())).await.expect("idempotency store");
        let mut config = mailbox_config_default();
        config.capacity = capacity;
        Mailbox::new(config, name, TENANT.to_string(), NAMESPACE.to_string(), store, None).await.expect("mailbox")
    };
    let default_capacity = mailbox_config_default().capacity;
    let before = rss_bytes();
    let mut idle = Vec::with_capacity(IDLE);
    for i in 0..IDLE {
        idle.push(new_mailbox(format!("mb-idle-{i}"), default_capacity).await);
    }
    let idle_bytes = rss_bytes().saturating_sub(before) as f64 / IDLE as f64;
    let (mailbox, receiver) = new_mailbox("mb-queued".to_string(), QUEUED as u32 + 16).await;
    let before = rss_bytes();
    for _ in 0..QUEUED {
        mailbox.enqueue(message(vec![0; 16])).await.expect("enqueue");
    }
    let queued_bytes = rss_bytes().saturating_sub(before) as f64 / QUEUED as f64;
    drop((idle, mailbox, receiver));
    json!({ "idle_mailboxes": IDLE, "bytes_per_idle_mailbox": idle_bytes,
            "default_capacity": default_capacity, "queued_messages": QUEUED,
            "bytes_per_queued_message": queued_bytes })
}

/// One sender, then `concurrency` senders; a single count when they are the same, so the run
/// names stay unique.
fn sender_counts(concurrency: usize) -> Vec<usize> {
    if concurrency == 1 {
        vec![1]
    } else {
        vec![1, concurrency]
    }
}

async fn tell(node: &Node, messages: usize, concurrency: usize) -> Value {
    let mut runs = Vec::new();
    for senders in sender_counts(concurrency) {
        let shared = Shared::new();
        let mut actors = Vec::new();
        for i in 0..senders {
            actors.push(spawn(node, &format!("tell-{senders}-{i}"), &shared).await);
        }
        let per = messages / senders;
        shared.expect((per * senders) as u64);
        let mut latency = Samples::default();
        let (parts, wall, cpu) = timed(async {
            let tasks: Vec<_> = actors
                .into_iter()
                .map(|actor| {
                    tokio::spawn(async move {
                        let mut local = Samples::default();
                        let mut full = 0u64;
                        for _ in 0..per {
                            // A full mailbox is backpressure, not a failure: yield and retry,
                            // timing only the attempt that was accepted.
                            loop {
                                let t = Instant::now();
                                match actor.tell(&ctx(), message(vec![0; 16])).await {
                                    Ok(()) => {
                                        local.add(t.elapsed());
                                        break;
                                    }
                                    Err(ActorRefError::MailboxFull { .. }) => {
                                        full += 1;
                                        tokio::task::yield_now().await;
                                    }
                                    Err(e) => panic!("tell: {e:?}"),
                                }
                            }
                        }
                        (local.0, full)
                    })
                })
                .collect();
            let mut all = Vec::new();
            let mut full = 0;
            for task in tasks {
                let (samples, rejected) = task.await.expect("sender");
                all.extend(samples);
                full += rejected;
            }
            shared.all_handled().await;
            (all, full)
        })
        .await;
        let (parts, mailbox_full) = parts;
        latency.0 = parts;
        let total = per * senders;
        runs.push(json!({
            "senders": senders, "messages": total, "per_sec": rate(total, wall),
            "cpu_us_per_message": cpu * 1e6 / total as f64, "enqueue_latency": latency.summary(),
            "mailbox_full_retries": mailbox_full,
        }));
    }
    json!({ "runs": runs })
}

/// Members of the benchmark process group and broadcasts sent to it.
const GROUP_MEMBERS: usize = 500;
const GROUP_BROADCASTS: usize = 100;

/// Cost of a process group: join `GROUP_MEMBERS` actors, then publish `GROUP_BROADCASTS`
/// messages to all of them. Delivery is checked against the handler count, so a publish that
/// reports success but loses a message fails the run.
async fn process_group(node: &Node) -> Value {
    let groups = node.service_locator().process_group_service().await.expect("process group service");
    let shared = Shared::new();
    let mut members = Vec::new();
    for i in 0..GROUP_MEMBERS {
        members.push(spawn(node, &format!("pg-{i}"), &shared).await);
    }
    let group = "bench-group";
    groups.create_group(&ctx(), group).await.expect("create group");
    let (_, join_wall, _) = timed(async {
        for member in &members {
            groups.join_group(&ctx(), group, &member.id().to_string(), vec![]).await.expect("join");
        }
    })
    .await;
    shared.expect((GROUP_MEMBERS * GROUP_BROADCASTS) as u64);
    let mut latency = Samples::default();
    let (_, wall, cpu) = timed(async {
        for _ in 0..GROUP_BROADCASTS {
            let t = Instant::now();
            let outcome = groups.publish_to_group(&ctx(), group, None, message(vec![0; 16])).await.expect("publish");
            latency.add(t.elapsed());
            assert_eq!(outcome.failed, 0, "publish could not reach every member");
        }
        shared.all_handled().await;
    })
    .await;
    groups.delete_group(&ctx(), group).await.expect("delete group");
    let deliveries = GROUP_MEMBERS * GROUP_BROADCASTS;
    json!({
        "members": GROUP_MEMBERS, "broadcasts": GROUP_BROADCASTS,
        "join_per_sec": rate(GROUP_MEMBERS, join_wall),
        "deliveries_per_sec": rate(deliveries, wall),
        "cpu_us_per_delivery": cpu * 1e6 / deliveries as f64,
        "publish_latency": latency.summary(),
    })
}

/// Pool bounds and the class workers are created from.
const POOL_MIN: u32 = 10;
const POOL_MAX: u32 = 200;
const POOL_CLASS: &str = "BenchWorker";

/// Cost of an elastic pool under contention: `concurrency` clients each cycle checkout then
/// checkin, so checkout latency shows queueing once clients outnumber workers, and the pool
/// scales between `POOL_MIN` and `POOL_MAX`.
async fn elastic_pool(node: &Node, messages: usize, concurrency: usize) -> Value {
    let locator = node.service_locator();
    let shared = Shared::new();
    locator
        .get_behavior_registry()
        .await
        .expect("behavior registry")
        .register_simple(&ctx(), NAMESPACE, POOL_CLASS, move || {
            let shared = shared.clone();
            async move { Ok(Box::new(BenchActor { shared }) as Box<dyn Actor>) }
        })
        .await
        .expect("register worker class");
    let pools = locator.get_elastic_pool_service().await.expect("elastic pool service");
    let config = PoolConfig {
        name: "bench-pool".to_string(),
        actor_config: Some(PoolActorConfig { actor_type: POOL_CLASS.to_string(), ..Default::default() }),
        min_size: POOL_MIN,
        max_size: POOL_MAX,
        initial_size: POOL_MIN,
        ..Default::default()
    };
    pools.create_pool(&ctx(), config).await.expect("create pool");
    let cycles = (messages / 20 / concurrency).max(1);
    let (parts, wall, cpu) = timed(async {
        let tasks: Vec<_> = (0..concurrency)
            .map(|_| {
                let pools = pools.clone();
                tokio::spawn(async move {
                    let mut checkout = Samples::default();
                    for _ in 0..cycles {
                        let t = Instant::now();
                        let handle = pools.checkout(&ctx(), "bench-pool", WAIT).await.expect("checkout");
                        checkout.add(t.elapsed());
                        pools
                            .checkin(&ctx(), "bench-pool", &handle.actor_id, &handle.checkout_id, true)
                            .await
                            .expect("checkin");
                    }
                    checkout.0
                })
            })
            .collect();
        let mut all = Vec::new();
        for task in tasks {
            all.extend(task.await.expect("client"));
        }
        all
    })
    .await;
    let metrics = pools.get_metrics(&ctx(), "bench-pool").await.expect("pool metrics");
    pools.delete_pool(&ctx(), "bench-pool", true).await.expect("delete pool");
    let total = cycles * concurrency;
    let mut latency = Samples(parts);
    json!({
        "clients": concurrency, "cycles": total, "pool_min": POOL_MIN, "pool_max": POOL_MAX,
        "cycles_per_sec": rate(total, wall), "cpu_us_per_cycle": cpu * 1e6 / total as f64,
        "checkout_latency": latency.summary(), "workers_at_end": metrics.total_actors,
    })
}

/// Shard group size and collective rounds per operation.
const SHARD_COUNT: u32 = 500;
const SHARD_ROUNDS: usize = 20;
const SHARD_CLASS: &str = "BenchShard";

/// Cost of the shard-group collectives over `SHARD_COUNT` in-process shards: scatter-gather,
/// all-reduce (SUM of one number per shard) and barrier, each `SHARD_ROUNDS` times. Every
/// response is checked for one answer per shard, so a lost shard fails the run.
async fn shard_group(node: &Node) -> Value {
    let locator = node.service_locator();
    let shared = Shared::new();
    locator
        .get_behavior_registry()
        .await
        .expect("behavior registry")
        .register_simple(&ctx(), NAMESPACE, SHARD_CLASS, move || {
            let shared = shared.clone();
            async move { Ok(Box::new(BenchActor { shared }) as Box<dyn Actor>) }
        })
        .await
        .expect("register shard class");
    let actors = locator.get_actor_service().await.expect("actor service");
    let group = "bench-shards".to_string();
    let (_, create_wall, _) = timed(async {
        actors
            .create_shard_group(
                &ctx(),
                CreateShardGroupRequest {
                    config: Some(DataParallelConfig {
                        group_id: group.clone(),
                        shard_count: SHARD_COUNT,
                        ..Default::default()
                    }),
                    actor_type: SHARD_CLASS.to_string(),
                    ..Default::default()
                },
            )
            .await
            .expect("create shard group")
    })
    .await;
    let timeout = Some(plexspaces_proto::prost_types::Duration { seconds: WAIT.as_secs() as i64, nanos: 0 });
    // A shard echoes its payload, so a JSON number comes back as the number to reduce.
    let query = || message(b"1".to_vec());
    let expect_all = |answers: usize, what: &str| assert_eq!(answers, SHARD_COUNT as usize, "{what}: a shard did not answer");

    let mut scatter = Samples::default();
    let mut reduce = Samples::default();
    let mut barrier = Samples::default();
    let (_, wall, cpu) = timed(async {
        for round in 0..SHARD_ROUNDS {
            let t = Instant::now();
            let sg = actors
                .scatter_gather(
                    &ctx(),
                    ScatterGatherRequest { group_id: group.clone(), query: Some(query()), timeout, ..Default::default() },
                )
                .await
                .expect("scatter_gather");
            scatter.add(t.elapsed());
            expect_all(sg.shard_responses.len(), "scatter_gather");

            let t = Instant::now();
            let ar = actors
                .all_reduce_shard_group(
                    &ctx(),
                    AllReduceShardGroupRequest {
                        group_id: group.clone(),
                        map_function: Some(query()),
                        timeout,
                        reduction: CollectiveReduction::CollectiveReductionSum as i32,
                        ..Default::default()
                    },
                )
                .await
                .expect("all_reduce");
            reduce.add(t.elapsed());
            expect_all(ar.shard_responses.len(), "all_reduce");
            let sum: serde_json::Value = serde_json::from_slice(&ar.result.expect("reduced result").payload).expect("json sum");
            assert_eq!(sum, json!(SHARD_COUNT), "SUM of one per shard");

            let t = Instant::now();
            let b = actors
                .barrier_shard_group(
                    &ctx(),
                    BarrierShardGroupRequest {
                        group_id: group.clone(),
                        barrier_id: "bench".to_string(),
                        round: round as u64,
                        timeout,
                        ..Default::default()
                    },
                )
                .await
                .expect("barrier");
            barrier.add(t.elapsed());
            expect_all(b.arrived_shards as usize, "barrier");
        }
    })
    .await;
    let operations = SHARD_ROUNDS * 3;
    json!({
        "shards": SHARD_COUNT, "rounds": SHARD_ROUNDS,
        "create_per_sec": rate(SHARD_COUNT as usize, create_wall),
        "operations_per_sec": rate(operations, wall),
        "cpu_us_per_shard_answer": cpu * 1e6 / (operations * SHARD_COUNT as usize) as f64,
        "scatter_gather_latency": scatter.summary(), "all_reduce_latency": reduce.summary(),
        "barrier_latency": barrier.summary(),
    })
}

async fn ask(node: &Node, messages: usize, concurrency: usize) -> Value {
    let mut runs = Vec::new();
    for askers in sender_counts(concurrency) {
        let shared = Shared::new();
        let mut actors = Vec::new();
        for i in 0..askers {
            actors.push(spawn(node, &format!("ask-{askers}-{i}"), &shared).await);
        }
        // An ask is a full round trip, so fewer of them make a run of the same length.
        let per = (messages / 4 / askers).max(1);
        let (parts, wall, cpu) = timed(async {
            let tasks: Vec<_> = actors
                .into_iter()
                .map(|actor| {
                    tokio::spawn(async move {
                        let mut local = Samples::default();
                        for _ in 0..per {
                            let t = Instant::now();
                            actor.ask(&ctx(), message(vec![0; 16]), Duration::from_secs(30)).await.expect("ask");
                            local.add(t.elapsed());
                        }
                        local.0
                    })
                })
                .collect();
            let mut all = Vec::new();
            for task in tasks {
                all.extend(task.await.expect("asker"));
            }
            all
        })
        .await;
        let mut latency = Samples(parts);
        let total = per * askers;
        runs.push(json!({
            "askers": askers, "asks": total, "per_sec": rate(total, wall),
            "cpu_us_per_ask": cpu * 1e6 / total as f64, "round_trip_latency": latency.summary(),
        }));
    }
    json!({ "runs": runs })
}

/// Round-trip ask latency by payload size: the framework hop shares the payload bytes, so the
/// latency must not grow with the size (a copy or re-encode per hop would show here).
async fn payload_sizes(node: &Node, messages: usize) -> Value {
    let shared = Shared::new();
    let actor = spawn(node, "payload-size", &shared).await;
    let per = (messages / 8).max(200);
    let mut sizes = Vec::new();
    for size in [16usize, 4 * 1024, 64 * 1024, 1024 * 1024] {
        let body = vec![7u8; size];
        let mut latency = Samples::default();
        for _ in 0..per {
            let mut m = message(Vec::new());
            m.payload = body.clone();
            let t = Instant::now();
            actor.ask(&ctx(), m, Duration::from_secs(30)).await.expect("ask");
            latency.add(t.elapsed());
        }
        sizes.push(json!({ "payload_bytes": size, "round_trip_latency": latency.summary() }));
    }
    json!({ "sizes": sizes })
}

/// Mailbox cost with deduplication off, with unique keys and with every message a duplicate.
async fn idempotency(messages: usize) -> Value {
    let mut modes = Vec::new();
    for mode in ["off", "on_unique_keys", "on_duplicate_keys"] {
        let store = create_idempotency_store(Some(&IdempotencyConfig {
            enabled: mode != "off",
            capacity_per_bucket: 0,
            ..Default::default()
        }))
        .await
        .expect("idempotency store");
        let mut config = mailbox_config_default();
        config.capacity = (messages as u32).saturating_add(16);
        let (mailbox, mut receiver) = Mailbox::new(
            config, format!("idem-{mode}"), TENANT.to_string(), NAMESPACE.to_string(), store, None,
        )
        .await
        .expect("mailbox");
        let mut enqueue = Samples::default();
        let expected = if mode == "on_duplicate_keys" { 1 } else { messages };
        let (delivered, wall, cpu) = timed(async {
            for i in 0..messages {
                let mut m = message(vec![0; 16]);
                m.idempotency_key = match mode {
                    "off" => String::new(),
                    "on_unique_keys" => format!("key-{i}"),
                    _ => "same-key".to_string(),
                };
                let t = Instant::now();
                mailbox.enqueue(m).await.expect("enqueue");
                enqueue.add(t.elapsed());
            }
            mailbox.close_intake();
            // Drain exactly what must arrive, so the wall time holds no idle wait.
            let mut delivered = 0usize;
            while delivered < expected
                && receiver.dequeue_with_timeout(Some(Duration::from_secs(5))).await.is_some()
            {
                delivered += 1;
            }
            delivered
        })
        .await;
        // Outside the measured window: nothing beyond `expected` may be queued.
        let extra = receiver.dequeue_with_timeout(Some(Duration::from_millis(50))).await.is_some();
        modes.push(json!({
            "mode": mode, "messages": messages, "expected": expected, "delivered": delivered,
            "extra_delivered": extra,
            "per_sec": rate(messages, wall), "cpu_us_per_message": cpu * 1e6 / messages as f64,
            "enqueue_latency": enqueue.summary(),
        }));
    }
    json!({ "modes": modes })
}

/// Direct tell against the outbox: enqueue latency and enqueue-to-handled latency.
async fn outbox(port: u16, messages: usize) -> Value {
    let db = format!("/tmp/actor-bench-{}.db", ulid::Ulid::new());
    let runtime = RuntimeConfig {
        outbox: Some(OutboxRuntimeConfig { enabled: true, ..Default::default() }),
        ..Default::default()
    };
    let node: Node = NodeBuilder::new(OUTBOX_NODE)
        .with_release_spec(ReleaseSpec { runtime: Some(runtime), ..Default::default() })
        .with_shared_db_connection_string(db.clone())
        .with_listen_addr(format!("127.0.0.1:{port}"))
        .with_clustering_enabled(false)
        .build_started()
        .await;
    node.wait_ready().await.expect("node ready");
    let outbox = node.service_locator().get_outbox_service().await.expect("outbox service");
    let messages = messages.min(20_000);

    let mut result = serde_json::Map::new();
    for via in ["tell", "outbox"] {
        println!("outbox section: sending {messages} via {via}");
        let shared = Shared::new();
        let actor = spawn(&node, &format!("sink-{via}"), &shared).await;
        let target = actor.id().to_string();
        shared.expect(messages as u64);
        let mut enqueue = Samples::default();
        let ((), wall, cpu) = timed(async {
            for _ in 0..messages {
                let sent = shared.origin.elapsed().as_nanos() as u64;
                let mut payload = sent.max(1).to_le_bytes().to_vec();
                payload.extend_from_slice(&[0; 8]);
                let mut m = message(payload);
                m.receiver_id = target.clone();
                let t = Instant::now();
                if via == "tell" {
                    actor.tell(&ctx(), m).await.expect("tell");
                } else {
                    outbox.enqueue(&ctx(), OUTBOX_NODE, m).await.expect("enqueue");
                }
                enqueue.add(t.elapsed());
            }
            shared.all_handled().await;
        })
        .await;
        let mut delays = std::mem::take(&mut *shared.delays.lock().expect("delays"));
        result.insert(via.to_string(), json!({
            "messages": messages, "per_sec": rate(messages, wall),
            "cpu_us_per_message": cpu * 1e6 / messages as f64,
            "enqueue_latency": enqueue.summary(), "enqueue_to_handled": delays.summary(),
        }));
    }
    let _ = node.shutdown(Duration::from_secs(10)).await;
    let _ = std::fs::remove_file(&db);
    Value::Object(result)
}

mod delivery;

// ─── report ──────────────────────────────────────────────────────────────────

fn us(v: &Value, key: &str) -> String {
    match v.get(key).and_then(Value::as_f64) {
        Some(x) if x >= 1000.0 => format!("{:.2}ms", x / 1000.0),
        Some(x) => format!("{x:.1}µs"),
        None => "–".to_string(),
    }
}

fn lat(v: &Value) -> String {
    format!("p50={} p90={} p99={} p99.9={} max={}", us(v, "p50_us"), us(v, "p90_us"), us(v, "p99_us"), us(v, "p999_us"), us(v, "max_us"))
}

fn print_report(report: &Value) {
    println!("\n══ actor_bench: in-process framework cost (no HTTP) ══");
    if let Some(fp) = report.get("footprint") {
        println!("\nACTOR FOOTPRINT  (RSS growth per actor; includes mailbox, registry entry, task)");
        for l in fp["levels"].as_array().into_iter().flatten() {
            println!(
                "  {:>7} actors  RSS {:>8.1} MB  {:>8.0} B/actor  spawn {:>8.0}/s  cpu {:>6.1}µs/actor  spawn {}",
                l["actors"], l["rss_mb"].as_f64().unwrap_or(0.0), l["bytes_per_actor"].as_f64().unwrap_or(0.0),
                l["spawn_per_sec"].as_f64().unwrap_or(0.0), l["spawn_cpu_us_per_actor"].as_f64().unwrap_or(0.0),
                lat(&l["spawn_latency"]),
            );
        }
        if let Some(mb) = fp.get("mailbox") {
            println!(
                "  mailbox alone: {:.0} B per idle mailbox (capacity {}), {:.0} B per queued message",
                mb["bytes_per_idle_mailbox"].as_f64().unwrap_or(0.0), mb["default_capacity"],
                mb["bytes_per_queued_message"].as_f64().unwrap_or(0.0),
            );
        }
    }
    for (key, title, count, lat_key) in [
        ("tell", "TELL  (enqueue latency of the call; per_sec = until the handler ran)", "senders", "enqueue_latency"),
        ("ask", "ASK  (full round trip)", "askers", "round_trip_latency"),
    ] {
        if let Some(section) = report.get(key) {
            println!("\n{title}");
            for r in section["runs"].as_array().into_iter().flatten() {
                println!(
                    "  {:>3} {:<8} {:>10.0}/s  cpu {:>6.2}µs/msg  {}{}",
                    r[count], count, r["per_sec"].as_f64().unwrap_or(0.0),
                    r["cpu_us_per_message"].as_f64().or(r["cpu_us_per_ask"].as_f64()).unwrap_or(0.0),
                    lat(&r[lat_key]),
                    r["mailbox_full_retries"].as_u64().filter(|n| *n > 0)
                        .map_or(String::new(), |n| format!("  (mailbox full {n}x)")),
                );
            }
        }
    }
    if let Some(section) = report.get("idempotency") {
        println!("\nIDEMPOTENCY  (mailbox enqueue + drain; duplicates are dropped at enqueue)");
        for m in section["modes"].as_array().into_iter().flatten() {
            println!(
                "  {:<18} delivered {:>7}/{:<7} {:>10.0}/s  cpu {:>6.2}µs/msg  enqueue {}",
                m["mode"].as_str().unwrap_or(""), m["delivered"], m["messages"],
                m["per_sec"].as_f64().unwrap_or(0.0), m["cpu_us_per_message"].as_f64().unwrap_or(0.0),
                lat(&m["enqueue_latency"]),
            );
        }
    }
    if let Some(pg) = report.get("process_group") {
        println!("\nPROCESS GROUP  ({} members, {} broadcasts)", pg["members"], pg["broadcasts"]);
        println!(
            "  join {:>9.0}/s   deliver {:>9.0}/s   cpu {:>6.2}µs/delivery   publish {}",
            pg["join_per_sec"].as_f64().unwrap_or(0.0), pg["deliveries_per_sec"].as_f64().unwrap_or(0.0),
            pg["cpu_us_per_delivery"].as_f64().unwrap_or(0.0), lat(&pg["publish_latency"]),
        );
    }
    if let Some(sg) = report.get("shard_group") {
        println!("\nSHARD GROUP  ({} shards, {} rounds of scatter-gather, all-reduce, barrier)", sg["shards"], sg["rounds"]);
        println!(
            "  create {:>9.0} shards/s   cpu {:>6.3}µs/shard answer\n  scatter-gather {}\n  all-reduce     {}\n  barrier        {}",
            sg["create_per_sec"].as_f64().unwrap_or(0.0), sg["cpu_us_per_shard_answer"].as_f64().unwrap_or(0.0),
            lat(&sg["scatter_gather_latency"]), lat(&sg["all_reduce_latency"]), lat(&sg["barrier_latency"]),
        );
    }
    if let Some(ep) = report.get("elastic_pool") {
        println!("\nELASTIC POOL  ({} clients, workers {}..{})", ep["clients"], ep["pool_min"], ep["pool_max"]);
        println!(
            "  {:>9.0} checkout+checkin/s   cpu {:>6.2}µs/cycle   workers at end {}   checkout {}",
            ep["cycles_per_sec"].as_f64().unwrap_or(0.0), ep["cpu_us_per_cycle"].as_f64().unwrap_or(0.0),
            ep["workers_at_end"], lat(&ep["checkout_latency"]),
        );
    }
    if let Some(section) = report.get("outbox") {
        println!("\nOUTBOX  (direct tell vs the DB-backed outbox, same actor, same node)");
        for via in ["tell", "outbox"] {
            let v = &section[via];
            println!(
                "  {:<7} {:>9.0}/s  cpu {:>7.1}µs/msg\n          enqueue {}\n          to handled {}",
                via, v["per_sec"].as_f64().unwrap_or(0.0), v["cpu_us_per_message"].as_f64().unwrap_or(0.0),
                lat(&v["enqueue_latency"]), lat(&v["enqueue_to_handled"]),
            );
        }
    }
    if let Some(scenarios) = report.get("delivery").and_then(Value::as_object) {
        println!("\nDELIVERY  (per_sec is end to end; x = baseline per_sec / case per_sec; cpu shown for runs of 1 s or more)");
        for (scenario, cases) in scenarios {
            let Some(cases) = cases.as_array() else { continue };
            let base = cases.first().and_then(|c| c["per_sec"].as_f64()).unwrap_or(0.0);
            println!("  {scenario}");
            for c in cases {
                let per_sec = c["per_sec"].as_f64().unwrap_or(0.0);
                let versus = if c["kind"] == "handwritten" && std::ptr::eq(c, &cases[0]) {
                    "baseline".to_string()
                } else {
                    format!("{:.1}x", base / per_sec.max(f64::MIN_POSITIVE))
                };
                let cpu = c["wall_secs"].as_f64().filter(|w| *w >= 1.0).and_then(|_| c["cpu_us_per_message"].as_f64());
                println!(
                    "    {:<12} {:<22} {:<30} {:>11.0}/s {:>9}  cpu {:>8}  p50 {:>9} p99 {:>9}",
                    c["kind"].as_str().unwrap_or(""), c["name"].as_str().unwrap_or(""), c["config"].as_str().unwrap_or(""),
                    per_sec, versus, cpu.map_or("-".into(), |v| format!("{v:.2}µs")),
                    us(&c["send_latency"], "p50_us"), us(&c["send_latency"], "p99_us"),
                );
                if let Some(events) = c["events_per_sec"].as_f64() {
                    println!("    {:<12} {:>86.0} events/s", "", events);
                }
                if let Some(n) = c["connection_attempts"].as_u64() {
                    println!("    {:<12} connection attempts while open: {n}", "");
                }
            }
        }
    }
    println!();
}

/// Starts a node on its own database, so the benchmark never touches the developer's
/// `~/plexspaces`.
async fn start_bench_node(port: u16) -> (Node, String) {
    let db = format!("/tmp/actor-bench-{}.db", ulid::Ulid::new());
    let node: Node = NodeBuilder::new("bench-node")
        .with_shared_db_connection_string(db.clone())
        .with_listen_addr(format!("127.0.0.1:{port}"))
        .with_clustering_enabled(false)
        .build_started()
        .await;
    node.wait_ready().await.expect("node ready");
    (node, db)
}

async fn stop_bench_node(node: Node, db: &str) {
    let _ = node.shutdown(Duration::from_secs(10)).await;
    let _ = std::fs::remove_file(db);
}

#[tokio::main]
async fn main() {
    #[cfg(feature = "heap-profile")]
    let _heap_profiler = dhat::Profiler::new_heap();
    // Framework logs go to stderr at the RUST_LOG level (default: warnings and errors).
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .init();
    let options = parse_args();
    let wants = |s: &str| options.sections.iter().any(|x| x == s);
    let mut report = serde_json::Map::new();
    report.insert("messages".into(), json!(options.messages));
    report.insert("concurrency".into(), json!(options.concurrency));
    report.insert("baseline_rss_mb".into(), json!(rss_bytes() as f64 / 1_048_576.0));

    // Footprint runs on a node of its own: tell and ask grow and recycle the allocator, which
    // would distort bytes per actor if they shared one.
    if wants("footprint") {
        let (node, db) = start_bench_node(options.port).await;
        report.insert("node_idle_rss_mb".into(), json!(rss_bytes() as f64 / 1_048_576.0));
        report.insert("footprint".into(), footprint(&node, &options.actors, options.max_rss_mb).await);
        stop_bench_node(node, &db).await;
    }
    if wants("process-group") {
        let (node, db) = start_bench_node(options.port).await;
        report.insert("process_group".into(), process_group(&node).await);
        stop_bench_node(node, &db).await;
    }
    if wants("shard-group") {
        let (node, db) = start_bench_node(options.port).await;
        report.insert("shard_group".into(), shard_group(&node).await);
        stop_bench_node(node, &db).await;
    }
    if wants("elastic-pool") {
        let (node, db) = start_bench_node(options.port).await;
        report.insert("elastic_pool".into(), elastic_pool(&node, options.messages, options.concurrency).await);
        stop_bench_node(node, &db).await;
    }
    if wants("payload") {
        let (node, db) = start_bench_node(options.port).await;
        report.insert("payload".into(), payload_sizes(&node, options.messages).await);
        stop_bench_node(node, &db).await;
    }
    if wants("tell") || wants("ask") {
        let (node, db) = start_bench_node(options.port).await;
        if wants("tell") {
            report.insert("tell".into(), tell(&node, options.messages, options.concurrency).await);
        }
        if wants("ask") {
            report.insert("ask".into(), ask(&node, options.messages, options.concurrency).await);
        }
        stop_bench_node(node, &db).await;
    }
    if wants("idempotency") {
        report.insert("idempotency".into(), idempotency(options.messages).await);
    }
    if wants("outbox") {
        report.insert("outbox".into(), outbox(options.port + 1, options.messages).await);
    }
    if wants("stages") {
        parity::stages_only(options.port + 3).await;
    }
    if wants("parity") {
        report.insert(
            "parity".into(),
            parity::parity(options.port + 3, options.messages, options.concurrency, options.spawn_count).await,
        );
    }
    if wants("passivation") {
        report.insert("passivation".into(), passivation::passivation(options.port + 4).await);
    }
    if wants("durable") {
        report.insert("durable".into(), durable::durable().await);
    }
    if wants("activation") {
        report.insert("activation".into(), passivation::activation(options.port + 8).await);
    }
    if wants("footprint-passive") {
        report.insert(
            "footprint-passive".into(),
            passivation::footprint_passive(options.port + 9, options.spawn_count).await,
        );
    }
    if wants("delivery") {
        report.insert("delivery".into(), delivery::delivery(options.port + 2).await);
    }

    let report = Value::Object(report);
    print_report(&report);
    if let Some(section) = report.get("parity") {
        parity::print(section);
    }
    if let Some(section) = report.get("payload") {
        println!("\nPAYLOAD  (ask round trip by payload size)");
        for size in section["sizes"].as_array().into_iter().flatten() {
            println!(
                "  {:>8} B  p50 {:>8.1}µs  p99 {:>8.1}µs",
                size["payload_bytes"],
                size["round_trip_latency"]["p50_us"].as_f64().unwrap_or(0.0),
                size["round_trip_latency"]["p99_us"].as_f64().unwrap_or(0.0)
            );
        }
    }
    if let Some(section) = report.get("durable") {
        durable::print(section);
    }
    if let Some(section) = report.get("activation") {
        passivation::print_activation(section);
    }
    if let Some(section) = report.get("passivation") {
        passivation::print(section);
    }
    if let Some(section) = report.get("footprint-passive") {
        passivation::print_footprint_passive(section);
    }
    if let Some(path) = options.out {
        std::fs::write(&path, serde_json::to_string_pretty(&report).expect("json")).expect("write --out");
        println!("JSON: {path}");
    }
    if let Some(limit) = options.assert_allocs_per_ask {
        assert!(cfg!(feature = "count-allocs"), "--assert-allocs-per-ask needs --features count-allocs");
        let measured = report["parity"]["operations"]
            .as_array()
            .and_then(|runs| {
                runs.iter().find(|r| r["variant"] == "actor" && r["op"] == "ask" && r["senders"] == 1)
            })
            .and_then(|run| run["allocs_per_op"].as_f64())
            .expect("--assert-allocs-per-ask needs the parity section");
        if measured > limit {
            eprintln!("FAIL: {measured:.1} allocations per ask exceed the limit of {limit:.1}");
            std::process::exit(1);
        }
    }
    if let Some(limit) = options.assert_spawn_bytes {
        let spawns = report["parity"]["spawn"]
            .as_array()
            .expect("--assert-spawn-bytes needs the parity section");
        for run in spawns.iter().filter(|r| r["variant"] != "tokio" && r["variant"] != "tokio+checks") {
            let measured = run["bytes_per_actor"].as_f64().expect("bytes_per_actor");
            if measured > limit {
                eprintln!("FAIL: a {} actor costs {measured:.0} bytes, over the limit of {limit:.0}", run["variant"]);
                std::process::exit(1);
            }
        }
    }
    if let Some(limit) = options.assert_bytes_per_actor {
        let measured = report["footprint"]["levels"]
            .as_array()
            .and_then(|levels| levels.last())
            .and_then(|level| level["bytes_per_actor"].as_f64())
            .expect("--assert-bytes-per-actor needs the footprint section to reach a level");
        if measured > limit {
            eprintln!("FAIL: {measured:.0} bytes per actor exceeds the limit of {limit:.0}");
            std::process::exit(1);
        }
    }
}
