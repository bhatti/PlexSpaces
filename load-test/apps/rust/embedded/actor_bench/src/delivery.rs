// SPDX-License-Identifier: AGPL-3.0-or-later

//! Delivery benchmark: every scenario runs a handwritten implementation (tokio mpsc, or a direct
//! SQLite channel for the durable one) next to the framework doing the same job, so each row
//! reads as "this is what the framework costs over code you would write yourself".
//! A scenario is a list of cases; the first one is the baseline the others are compared to.
//! `per_sec` is end to end (the handler saw every message); CPU is whole-process and only
//! meaningful for runs of a second or more (`ps` granularity), so the printer hides it below that.

use super::*;
use plexspaces_actor::{ActorService, SpawnedActorRef};
use plexspaces_channel::{Channel, ChannelScope, SqlChannel};
use plexspaces_proto::channel::v1::{channel_config, ChannelConfig, ChannelProvider, SqliteConfig};
use plexspaces_proto::common::v1::BackpressureStrategy;
use plexspaces_proto::mailbox::v1::{MailboxConfig, OrderingStrategy};
use plexspaces_sdk::{spawn_with_options, DeclaredFacets, SpawnOptions};
use std::future::Future;

/// Payload sizes: a metric point, a log line, a batch of events.
const PAYLOADS: [usize; 3] = [64, 1024, 16 * 1024];
/// In-memory cases are sized to run about a second or more so CPU is measurable.
const MEMORY_MESSAGES: usize = 1_000_000;
const LARGE_MESSAGES: usize = 200_000;
/// Durable cases are bound by the database, so they send fewer.
const DURABLE_MESSAGES: usize = 20_000;
const RELAY_BATCHES: [u32; 3] = [10, 100, 1000];
const REMOTE_NODE: &str = "bench-remote-node";
/// Events per message of the batching scenarios; every event is `EVENT_BYTES`.
const BATCHES: [usize; 4] = [1, 10, 100, 1000];
const EVENT_BYTES: usize = 160;
const BATCH_EVENTS: usize = 1_000_000;
const FAN: usize = 8;
const QUEUE: usize = 1024;
const TINY_QUEUE: usize = 16;

impl DeclaredFacets for BenchActor {
    fn declared_facets() -> &'static [&'static str] {
        &[]
    }
}

enum Outcome {
    Sent,
    /// Backpressure: the receiver's mailbox is full; retry after a yield.
    Full,
}

/// How a case sends: how many sender tasks, and the message size.
#[derive(Clone, Copy)]
struct Load {
    messages: usize,
    payload: usize,
    senders: usize,
}

impl Load {
    fn single(messages: usize, payload: usize) -> Self {
        Self { messages, payload, senders: 1 }
    }
}

/// One row of a scenario. `kind` is `handwritten` or `actor`; `config` says how it was set up.
fn case(kind: &str, name: &str, config: &str, mut result: Value) -> Value {
    result["kind"] = json!(kind);
    result["name"] = json!(name);
    result["config"] = json!(config);
    result
}

/// Sends `load.messages` through `send` from `load.senders` tasks and waits for the handler to
/// see them all.
async fn run_case<F, Fut>(shared: &Arc<Shared>, load: Load, send: F) -> Value
where
    F: Fn(Message) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Outcome> + Send,
{
    let n = load.messages / load.senders * load.senders;
    shared.expect(n as u64);
    let ((latency, full), wall, cpu) = timed(async {
        let tasks: Vec<_> = (0..load.senders)
            .map(|_| {
                let send = send.clone();
                tokio::spawn(async move {
                    let (mut latency, mut full) = (Samples::default(), 0u64);
                    for _ in 0..load.messages / load.senders {
                        loop {
                            let t = Instant::now();
                            match send(message(vec![0; load.payload])).await {
                                Outcome::Sent => {
                                    latency.add(t.elapsed());
                                    break;
                                }
                                Outcome::Full => {
                                    full += 1;
                                    tokio::task::yield_now().await;
                                }
                            }
                        }
                    }
                    (latency, full)
                })
            })
            .collect();
        let (mut all, mut full) = (Samples::default(), 0u64);
        for task in tasks {
            let (latency, retries) = task.await.expect("sender");
            all.0.extend(latency.0);
            full += retries;
        }
        shared.all_handled().await;
        (all, full)
    })
    .await;
    let mut latency = latency;
    json!({
        "messages": n, "payload_bytes": load.payload, "senders": load.senders,
        "wall_secs": wall, "per_sec": rate(n, wall), "cpu_us_per_message": cpu * 1e6 / n as f64,
        "send_latency": latency.summary(), "mailbox_full_retries": full,
    })
}

fn outcome(result: Result<(), ActorRefError>) -> Outcome {
    match result {
        Ok(()) => Outcome::Sent,
        Err(ActorRefError::MailboxFull { .. }) => Outcome::Full,
        Err(e) => panic!("tell: {e:?}"),
    }
}

/// How the handwritten sender reacts to a full queue.
#[derive(Clone, Copy)]
enum Full {
    /// `send().await`: the sender parks until there is room.
    Park,
    /// `try_send`, then yield and retry: what a `tell` caller does on an `ERROR` mailbox.
    Retry,
}

/// Handwritten baseline: `consumers` tokio mpsc queues of `queue` slots, each with one task that
/// counts. Messages go round-robin across the queues.
async fn handwritten(load: Load, consumers: usize, queue: usize, full: Full) -> Value {
    let shared = Shared::new();
    let (mut txs, mut tasks) = (Vec::new(), Vec::new());
    for _ in 0..consumers {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Message>(queue);
        let consumer = shared.clone();
        tasks.push(tokio::spawn(async move {
            while let Some(_message) = rx.recv().await {
                let handled = consumer.handled.fetch_add(1, Ordering::SeqCst) + 1;
                if handled >= consumer.target.load(Ordering::SeqCst) {
                    consumer.done.notify_one();
                }
            }
        }));
        txs.push(tx);
    }
    let txs = Arc::new(txs);
    let next = Arc::new(AtomicU64::new(0));
    let result = run_case(&shared, load, {
        let txs = txs.clone();
        move |m| {
            let txs = txs.clone();
            let tx = if txs.len() == 1 { 0 } else { next.fetch_add(1, Ordering::Relaxed) as usize % txs.len() };
            async move {
                match full {
                    Full::Park => {
                        txs[tx].send(m).await.expect("consumer alive");
                        Outcome::Sent
                    }
                    Full::Retry => match txs[tx].try_send(m) {
                        Ok(()) => Outcome::Sent,
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Outcome::Full,
                        Err(e) => panic!("consumer alive: {e}"),
                    },
                }
            }
        }
    })
    .await;
    drop(txs);
    for task in tasks {
        task.await.expect("consumer");
    }
    result
}

fn mailbox(capacity: u32, ordering: OrderingStrategy, block: bool) -> MailboxConfig {
    MailboxConfig {
        capacity,
        ordering_strategy: ordering as i32,
        backpressure_strategy: if block {
            BackpressureStrategy::BackpressureStrategyBlock as i32
        } else {
            mailbox_config_default().backpressure_strategy
        },
        ..mailbox_config_default()
    }
}

/// `count` actors sharing one handler counter, each with its own mailbox.
async fn spawn_actors(node: &Node, name: &str, count: usize, shared: &Arc<Shared>, config: MailboxConfig) -> Vec<ActorRef> {
    let mut actors = Vec::new();
    for i in 0..count {
        let name = format!("{name}-{i}");
        actors.push(
            spawn_with_options(
                &ctx(),
                node.service_locator(),
                name.clone(),
                NAMESPACE,
                BenchActor { shared: shared.clone() },
                SpawnOptions::new().with_mailbox(config.clone()),
            )
            .await
            .unwrap_or_else(|e| panic!("spawn {name}: {e}")),
        );
    }
    actors
}

/// `tell` through an `ActorRef`, round-robin over `actors`.
async fn tell_case(shared: &Arc<Shared>, load: Load, actors: Vec<ActorRef>, c: &Arc<RequestContext>) -> Value {
    let actors = Arc::new(actors);
    let next = Arc::new(AtomicU64::new(0));
    run_case(shared, load, {
        let (actors, c) = (actors.clone(), c.clone());
        move |m| {
            let i = if actors.len() == 1 { 0 } else { next.fetch_add(1, Ordering::Relaxed) as usize % actors.len() };
            let (actor, c) = (actors[i].clone(), c.clone());
            async move { outcome(actor.tell(&c, m).await) }
        }
    })
    .await
}

/// The remote peer of the hop cases: accepts every send, or refuses as unreachable.
struct Peer {
    down: std::sync::atomic::AtomicBool,
    calls: AtomicU64,
}

#[async_trait]
impl ActorService for Peer {
    async fn send(&self, _: &RequestContext, _: &str, _: Message) -> Result<String, plexspaces_service_traits::ActorSendError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.down.load(Ordering::Relaxed) {
            return Err(plexspaces_service_traits::ActorSendError::Unavailable("down".into()));
        }
        Ok(String::new())
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>> {
        Err("not used".into())
    }
}

/// Calls per second of `call`, with the CPU it cost.
async fn run_calls<F, Fut>(n: usize, call: F) -> Value
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut latency = Samples::default();
    let ((), wall, cpu) = timed(async {
        for _ in 0..n {
            let t = Instant::now();
            call().await;
            latency.add(t.elapsed());
        }
    })
    .await;
    json!({ "messages": n, "wall_secs": wall, "per_sec": rate(n, wall),
            "cpu_us_per_message": cpu * 1e6 / n as f64, "send_latency": latency.summary() })
}

/// Handwritten durable baseline: the framework's SQLite channel used directly, one producer
/// task sending and one consumer receiving `batch` at a time and acking each message. This is
/// the storage floor the outbox cannot beat; the outbox adds the relay and the registry hop.
async fn durable_floor(batch: u32, ack_together: bool) -> Value {
    let db = format!("/tmp/actor-bench-{}.db", ulid::Ulid::new());
    let config = ChannelConfig {
        name: "floor".to_string(),
        provider: ChannelProvider::ChannelProviderSqlite as i32,
        backend_config: Some(channel_config::BackendConfig::Sqlite(SqliteConfig {
            database_path: db.clone(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let scope = ChannelScope::from_context(&ctx()).expect("scope");
    let channel = Arc::new(SqlChannel::open_sqlite(&scope, config).await.expect("open channel"));
    let n = DURABLE_MESSAGES;
    let (_, wall, cpu) = timed(async {
        let producer = {
            let channel = channel.clone();
            tokio::spawn(async move {
                for _ in 0..n {
                    channel.send(message(vec![0; 64])).await.expect("send");
                }
            })
        };
        let mut done = 0;
        while done < n {
            let received = channel.receive(batch).await.expect("receive");
            done += received.len();
            if ack_together {
                let ids: Vec<String> = received.into_iter().map(|m| m.id).collect();
                channel.ack_many(&ids).await.expect("ack_many");
            } else {
                for m in received {
                    channel.ack(&m.id).await.expect("ack");
                }
            }
        }
        producer.await.expect("producer");
    })
    .await;
    let _ = std::fs::remove_file(&db);
    json!({ "messages": n, "payload_bytes": 64, "senders": 1, "wall_secs": wall, "per_sec": rate(n, wall),
            "cpu_us_per_message": cpu * 1e6 / n as f64 })
}

/// Outbox enqueue-to-handled throughput for one relay batch size, on a node of its own. The
/// destination is this node, so the cost is storage plus relay, not network.
async fn outbox_case(port: u16, batch_size: u32) -> Value {
    let db = format!("/tmp/actor-bench-{}.db", ulid::Ulid::new());
    let runtime = RuntimeConfig {
        outbox: Some(OutboxRuntimeConfig { enabled: true, batch_size, ..Default::default() }),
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
    let shared = Shared::new();
    let actor = spawn(&node, "relay-sink", &shared).await;
    let target = actor.id().to_string();
    let c = Arc::new(ctx());
    let result = run_case(&shared, Load::single(DURABLE_MESSAGES, 64), move |mut m| {
        m.receiver_id = target.clone();
        let (outbox, c) = (outbox.clone(), c.clone());
        async move {
            outbox.enqueue(&c, OUTBOX_NODE, m).await.expect("enqueue");
            Outcome::Sent
        }
    })
    .await;
    let _ = node.shutdown(Duration::from_secs(10)).await;
    let _ = std::fs::remove_file(&db);
    result
}

/// Runs every scenario; the report maps scenario name to its list of cases.
pub(crate) async fn delivery(port: u16) -> Value {
    let mut scenarios = serde_json::Map::new();
    let db = format!("/tmp/actor-bench-{}.db", ulid::Ulid::new());
    let runtime = RuntimeConfig {
        outbox: Some(OutboxRuntimeConfig { enabled: true, ..Default::default() }),
        ..Default::default()
    };
    let node: Node = NodeBuilder::new("bench-node")
        .with_release_spec(ReleaseSpec { runtime: Some(runtime), ..Default::default() })
        .with_shared_db_connection_string(db.clone())
        .with_listen_addr(format!("127.0.0.1:{port}"))
        .with_clustering_enabled(false)
        .build_started()
        .await;
    node.wait_ready().await.expect("node ready");
    // One context for everything: building it per message would charge the framework for the
    // harness (the handwritten side builds none).
    let c = Arc::new(ctx());
    let locator = node.service_locator();
    let registry = locator.actor_registry().await.expect("actor registry");
    let outbox = locator.get_outbox_service().await.expect("outbox service");
    let fifo = || OrderingStrategy::OrderingFifo;
    let default_mailbox = mailbox(QUEUE as u32, fifo(), false);

    // 1. One sender, one consumer, by payload size.
    for payload in PAYLOADS {
        println!("delivery: point to point, {payload} B");
        let n = if payload > 1024 { LARGE_MESSAGES } else { MEMORY_MESSAGES };
        let load = Load::single(n, payload);
        let mut cases = vec![case("handwritten", "mpsc", "queue 1024, send().await", handwritten(load, 1, QUEUE, Full::Park).await)];
        let shared = Shared::new();
        let actors = spawn_actors(&node, &format!("p2p-{payload}"), 1, &shared, default_mailbox.clone()).await;
        cases.push(case("actor", "tell", "mailbox 1024, ERROR", tell_case(&shared, load, actors, &c).await));
        let shared = Shared::new();
        let actors = spawn_actors(&node, &format!("rel-{payload}"), 1, &shared, default_mailbox.clone()).await;
        let id = actors[0].id().clone();
        cases.push(case(
            "actor",
            "tell_reliable (local)",
            "direct; no outbox, no breaker",
            run_case(&shared, load, {
                let (registry, outbox, c, id) = (registry.clone(), outbox.clone(), c.clone(), id);
                move |m| {
                    let (registry, outbox, c, id) = (registry.clone(), outbox.clone(), c.clone(), id.clone());
                    async move {
                        match registry.tell_reliable_via_service(&c, &id, m, &*outbox).await {
                            Ok(_) => Outcome::Sent,
                            Err(plexspaces_actor::ActorRegistryError::MailboxFull { .. }) => Outcome::Full,
                            Err(e) => panic!("tell_reliable: {e}"),
                        }
                    }
                }
            })
            .await,
        ));
        scenarios.insert(format!("point_to_point_{payload}B"), json!(cases));
    }

    // 2. Many senders, one consumer.
    println!("delivery: fan-in, {FAN} senders to one consumer");
    let load = Load { messages: MEMORY_MESSAGES, payload: 64, senders: FAN };
    let mut cases = vec![case("handwritten", "mpsc", "queue 1024, send().await", handwritten(load, 1, QUEUE, Full::Park).await)];
    let shared = Shared::new();
    let actors = spawn_actors(&node, "fan-in-error", 1, &shared, default_mailbox.clone()).await;
    cases.push(case("actor", "tell", "mailbox 1024, ERROR + retry", tell_case(&shared, load, actors, &c).await));
    let shared = Shared::new();
    let actors = spawn_actors(&node, "fan-in-block", 1, &shared, mailbox(QUEUE as u32, fifo(), true)).await;
    cases.push(case("actor", "tell", "mailbox 1024, BLOCK", tell_case(&shared, load, actors, &c).await));
    scenarios.insert(format!("fan_in_{FAN}_senders"), json!(cases));

    // 3. One sender, many consumers.
    println!("delivery: fan-out, one sender to {FAN} consumers");
    let load = Load::single(MEMORY_MESSAGES, 64);
    let mut cases = vec![case("handwritten", "mpsc", "8 queues, round-robin", handwritten(load, FAN, QUEUE, Full::Park).await)];
    let shared = Shared::new();
    let actors = spawn_actors(&node, "fan-out", FAN, &shared, default_mailbox.clone()).await;
    cases.push(case("actor", "tell", "8 actors, round-robin", tell_case(&shared, load, actors, &c).await));
    scenarios.insert(format!("fan_out_{FAN}_consumers"), json!(cases));

    // 4. Backpressure: a queue of 16 is full almost always.
    println!("delivery: backpressure, queue of {TINY_QUEUE}");
    let load = Load::single(MEMORY_MESSAGES, 64);
    let mut cases = vec![
        case("handwritten", "mpsc", "queue 16, try_send + yield", handwritten(load, 1, TINY_QUEUE, Full::Retry).await),
        case("handwritten", "mpsc", "queue 16, send().await", handwritten(load, 1, TINY_QUEUE, Full::Park).await),
    ];
    let shared = Shared::new();
    let actors = spawn_actors(&node, "tiny-error", 1, &shared, mailbox(TINY_QUEUE as u32, fifo(), false)).await;
    cases.push(case("actor", "tell", "mailbox 16, ERROR + retry", tell_case(&shared, load, actors, &c).await));
    let shared = Shared::new();
    let actors = spawn_actors(&node, "tiny-block", 1, &shared, mailbox(TINY_QUEUE as u32, fifo(), true)).await;
    cases.push(case("actor", "tell", "mailbox 16, BLOCK", tell_case(&shared, load, actors, &c).await));
    scenarios.insert("backpressure_queue_16".into(), json!(cases));

    // 5. Mailbox configuration, same load.
    println!("delivery: mailbox configurations");
    let load = Load::single(MEMORY_MESSAGES, 64);
    let mut cases = vec![case("handwritten", "mpsc", "queue 1024, send().await", handwritten(load, 1, QUEUE, Full::Park).await)];
    for (label, config) in [
        ("capacity 1024, FIFO", default_mailbox.clone()),
        ("capacity 1024, priority", mailbox(QUEUE as u32, OrderingStrategy::OrderingPriority, false)),
        ("capacity 65536, FIFO", mailbox(65_536, fifo(), false)),
    ] {
        let shared = Shared::new();
        let actors = spawn_actors(&node, &format!("cfg-{}", label.replace([' ', ','], "-")), 1, &shared, config).await;
        cases.push(case("actor", "tell", label, tell_case(&shared, load, actors, &c).await));
    }
    scenarios.insert("mailbox_configurations".into(), json!(cases));

    // 6. Batching: the same events packed k to a message. Delivery cost is per message, so the
    // cost per event should fall about k-fold until copying dominates.
    for k in BATCHES {
        println!("delivery: {k} events per message");
        let load = Load::single(BATCH_EVENTS / k, k * EVENT_BYTES);
        let events = |mut v: Value| {
            v["events_per_sec"] = json!(v["per_sec"].as_f64().unwrap_or(0.0) * k as f64);
            v
        };
        let mut cases = vec![case("handwritten", "mpsc", "queue 1024, send().await", events(handwritten(load, 1, QUEUE, Full::Park).await))];
        let shared = Shared::new();
        let actors = spawn_actors(&node, &format!("batch-{k}"), 1, &shared, default_mailbox.clone()).await;
        cases.push(case("actor", "tell", "mailbox 1024, ERROR", events(tell_case(&shared, load, actors, &c).await)));
        scenarios.insert(format!("batch_{k}_events_per_message"), json!(cases));
    }

    // 7. The remote hop: a direct call of the service, then the registry around it with a closed
    // and an open breaker. Calls, not messages; the peer is in-process, so no network time.
    let peer = Arc::new(Peer { down: Default::default(), calls: AtomicU64::new(0) });
    registry.set_actor_service(peer.clone()).await;
    let remote = ActorId::new("remote", "worker", NAMESPACE, REMOTE_NODE).expect("remote id");
    println!("delivery: remote hop");
    let n = MEMORY_MESSAGES;
    let mut cases = vec![case(
        "handwritten",
        "service call",
        "ActorService::send directly",
        run_calls(n, || {
            let (peer, c) = (peer.clone(), c.clone());
            async move {
                peer.send(&c, "x", message(vec![0; 64])).await.expect("send");
            }
        })
        .await,
    )];
    cases.push(case(
        "actor",
        "registry.tell",
        "breaker closed",
        run_calls(n, || {
            let (registry, remote, c) = (registry.clone(), remote.clone(), c.clone());
            async move {
                registry.tell(&c, &remote, message(vec![0; 64])).await.expect("tell");
            }
        })
        .await,
    ));
    peer.down.store(true, Ordering::Relaxed);
    let before = peer.calls.load(Ordering::Relaxed);
    let mut open = run_calls(n, || {
        let (registry, remote, c) = (registry.clone(), remote.clone(), c.clone());
        async move {
            registry.tell(&c, &remote, message(vec![0; 64])).await.expect_err("open circuit");
        }
    })
    .await;
    open["connection_attempts"] = json!(peer.calls.load(Ordering::Relaxed) - before);
    cases.push(case("actor", "registry.tell", "breaker open (peer down): fails fast", open));
    scenarios.insert("remote_hop".into(), json!(cases));

    let _ = node.shutdown(Duration::from_secs(10)).await;
    let _ = std::fs::remove_file(&db);

    // 8. Durable: the storage floor against the outbox. Every case stores each message, hands it
    // on and deletes it; the outbox delivers to an actor on its own node.
    println!("delivery: durable");
    let mut cases = vec![
        case("handwritten", "SQLite channel", "send, receive 100, ack each", durable_floor(100, false).await),
        case("handwritten", "SQLite channel", "send, receive 100, ack_many", durable_floor(100, true).await),
    ];
    for (i, batch) in RELAY_BATCHES.iter().enumerate() {
        println!("delivery: outbox relay batch {batch}");
        cases.push(case("actor", "outbox", &format!("relay batch {batch}"), outbox_case(port + 1 + i as u16, *batch).await));
    }
    scenarios.insert("durable".into(), json!(cases));
    Value::Object(scenarios)
}
