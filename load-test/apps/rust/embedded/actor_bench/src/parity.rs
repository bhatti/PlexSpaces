// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Parity section: what an actor adds on top of the tokio task and channel it is built from.
//
// Every variant runs the same handler (count the message, echo the payload on an ask) behind a
// bounded queue with the BLOCK policy, so a full queue slows the sender and never fails a send:
//   tokio        one task, bounded `mpsc`, `oneshot` reply: the floor
//   tokio+checks the same task plus the work every actor delivery does by design: the sender's
//                tenant and namespace compared with the target's, a request id per message, a
//                pending-ask table and timeout per ask, received/ok/ack counters. The gap to
//                `actor` is the framework's own overhead; the gap to `tokio` is what tenancy,
//                request ids and accounting cost anyone who needs them.
//   actor        `spawn_with_options` (regular actor)
//   virtual      `spawn_with_facets` with the virtual-actor facet
//   supervised   child of a one-for-one `Supervisor`, addressed through its registry-routed ref
// Each variant reports spawn cost (rate, CPU, bytes), tell and ask throughput, CPU and, when
// built with `--features count-allocs`, allocations per operation.

use crate::{
    allocations, cpu_secs, ctx, message, rate, rss_bytes, start_bench_node, stop_bench_node, timed, BenchActor,
    Node, Samples, Shared, NAMESPACE, TENANT,
};
use plexspaces_actor::{ActorBuilder, ChildSpec, ServiceLocator as _, StartedChild, SupervisionStrategy, Supervisor};
use plexspaces_proto::actor::v1::ActorConfig;
use plexspaces_proto::common::v1::BackpressureStrategy;
use plexspaces_proto::mailbox::v1::MailboxConfig;
use plexspaces_sdk::{create_facets, spawn_with_options, ActorRef, RequestContext, SpawnOptions};
use plexspaces_service_traits::ActorId;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// Mailbox and channel capacity of every variant.
const QUEUE: usize = 1024;
/// Node id of the node `start_bench_node` creates; supervised children are addressed under it.
const NODE_ID: &str = "bench-node";
/// Actor type the bench actor registers under (`BehaviorType::Custom("Bench")`).
const ACTOR_TYPE: &str = "Bench";

#[derive(Clone, Copy, PartialEq)]
enum Variant {
    Tokio,
    Checked,
    Actor,
    Virtual,
    Supervised,
}

impl Variant {
    const ALL: [Variant; 5] =
        [Variant::Tokio, Variant::Checked, Variant::Actor, Variant::Virtual, Variant::Supervised];

    fn name(self) -> &'static str {
        match self {
            Variant::Tokio => "tokio",
            Variant::Checked => "tokio+checks",
            Variant::Actor => "actor",
            Variant::Virtual => "virtual",
            Variant::Supervised => "supervised",
        }
    }
}

fn block_mailbox() -> MailboxConfig {
    MailboxConfig {
        capacity: QUEUE as u32,
        backpressure_strategy: BackpressureStrategy::BackpressureStrategyBlock as i32,
        ..plexspaces_channel::mailbox::mailbox_config_default()
    }
}

/// One call to the hand-written tokio actor; `reply` is set for an ask.
struct Call {
    payload: Vec<u8>,
    reply: Option<oneshot::Sender<Vec<u8>>>,
}

/// Where a sender delivers: a framework actor or the hand-written tokio actor.
enum Target {
    Actor(ActorRef),
    Tokio(mpsc::Sender<Call>),
    Checked(Arc<Checked>),
}

impl Target {
    async fn tell(&self, scope: &RequestContext) {
        match self {
            Target::Actor(actor) => actor.tell(scope, message(vec![0; 16])).await.expect("tell"),
            Target::Tokio(tx) => tx.send(Call { payload: vec![0; 16], reply: None }).await.expect("tokio tell"),
            Target::Checked(target) => target.tell(scope).await,
        }
    }

    async fn ask(&self, scope: &RequestContext) {
        match self {
            Target::Actor(actor) => {
                actor.ask(scope, message(vec![0; 16]), Duration::from_secs(30)).await.expect("ask");
            }
            Target::Checked(target) => target.ask(scope).await,
            Target::Tokio(tx) => {
                let (reply, answer) = oneshot::channel();
                tx.send(Call { payload: vec![0; 16], reply: Some(reply) }).await.expect("tokio ask");
                answer.await.expect("tokio reply");
            }
        }
    }
}

/// The floor: a task draining a bounded channel with the bench handler.
fn spawn_tokio(shared: &Arc<Shared>) -> Target {
    let (tx, mut rx) = mpsc::channel::<Call>(QUEUE);
    let shared = shared.clone();
    tokio::spawn(async move {
        while let Some(call) = rx.recv().await {
            if let Some(reply) = call.reply {
                let _ = reply.send(call.payload);
            }
            shared.count_handled();
        }
    });
    Target::Tokio(tx)
}

/// One call to the checked tokio actor.
struct CheckedCall {
    id: String,
    payload: Vec<u8>,
    correlation_id: Option<String>,
}

/// The tokio actor plus the work a delivery does by design (see the section header). Counters
/// are plain atomics, the pending-ask table a mutexed map: the simplest honest equivalents.
struct Checked {
    tx: mpsc::Sender<CheckedCall>,
    tenant: String,
    namespace: String,
    pending: std::sync::Mutex<std::collections::HashMap<String, oneshot::Sender<Vec<u8>>>>,
    accepted: std::sync::atomic::AtomicU64,
}

impl Checked {
    /// The sender's scope must be the actor's, as the registry requires for every delivery.
    fn check_scope(&self, scope: &RequestContext) {
        assert!(
            scope.tenant_id == self.tenant && scope.namespace == self.namespace,
            "scope mismatch"
        );
    }

    async fn tell(&self, scope: &RequestContext) {
        self.check_scope(scope);
        let id = format!("req-{}", ulid::Ulid::new());
        self.tx.send(CheckedCall { id, payload: vec![0; 16], correlation_id: None }).await.expect("checked tell");
    }

    async fn ask(&self, scope: &RequestContext) {
        self.check_scope(scope);
        let id = format!("req-{}", ulid::Ulid::new());
        let correlation_id = ulid::Ulid::new().to_string();
        let (reply, answer) = oneshot::channel();
        self.pending.lock().expect("pending").insert(correlation_id.clone(), reply);
        self.tx
            .send(CheckedCall { id, payload: vec![0; 16], correlation_id: Some(correlation_id) })
            .await
            .expect("checked ask");
        tokio::time::timeout(Duration::from_secs(30), answer).await.expect("checked timeout").expect("checked reply");
    }
}

/// The tokio floor with the by-design work added.
fn spawn_checked(shared: &Arc<Shared>) -> Target {
    let (tx, mut rx) = mpsc::channel::<CheckedCall>(QUEUE);
    let target = Arc::new(Checked {
        tx,
        tenant: TENANT.to_string(),
        namespace: NAMESPACE.to_string(),
        pending: Default::default(),
        accepted: Default::default(),
    });
    let (worker, shared) = (target.clone(), shared.clone());
    tokio::spawn(async move {
        while let Some(call) = rx.recv().await {
            worker.accepted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(correlation_id) = call.correlation_id {
                let reply = worker.pending.lock().expect("pending").remove(&correlation_id);
                if let Some(reply) = reply {
                    let _ = reply.send(call.payload);
                }
            }
            drop(call.id);
            shared.count_handled();
        }
    });
    Target::Checked(target)
}

/// Creates children of one supervisor; the supervisor lives as long as this value.
struct SupervisedSpawner {
    supervisor: Supervisor,
    shared: Arc<Shared>,
    locator: Arc<dyn plexspaces_actor::ServiceLocator>,
}

impl SupervisedSpawner {
    async fn new(node: &Node, shared: &Arc<Shared>) -> Self {
        let locator = node.service_locator();
        let registry = locator.actor_registry().await.expect("actor registry");
        let facets = locator.get_facet_registry().await.expect("facet registry").inner_clone();
        let id = ActorId::new("bench-supervisor", "supervisor", NAMESPACE, NODE_ID).expect("supervisor id");
        let (supervisor, mut events) = Supervisor::new(
            id,
            SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 },
            registry,
            facets,
        );
        // The supervisor reports every child start on this channel; nothing reads it here.
        tokio::spawn(async move { while events.recv().await.is_some() {} });
        Self { supervisor, shared: shared.clone(), locator }
    }

    async fn spawn(&self, name: &str) -> ActorRef {
        let (shared, locator, child) = (self.shared.clone(), self.locator.clone(), name.to_string());
        let start_fn: plexspaces_actor::StartFn = Arc::new(move || {
            let (shared, locator, child) = (shared.clone(), locator.clone(), child.clone());
            Box::pin(async move {
                let actor = ActorBuilder::new(Box::new(BenchActor { shared }))
                    .with_name(child)
                    .with_namespace(NAMESPACE)
                    .with_tenant_id(TENANT)
                    .with_config(Some(ActorConfig { mailbox: Some(block_mailbox()), ..Default::default() }))
                    .build(locator, NODE_ID)
                    .await
                    .map_err(|e| plexspaces_actor::ActorError::InvalidState(e.to_string()))?;
                Ok(StartedChild::Worker { actor: Box::new(actor) })
            })
        });
        let id = ActorId::new(name, ACTOR_TYPE, NAMESPACE, NODE_ID).expect("child id");
        self.supervisor.add_child(ChildSpec::worker(id, start_fn)).await.unwrap_or_else(|e| panic!("add_child {name}: {e}"))
    }
}

/// Creates one target of `variant`.
struct Spawner<'a> {
    node: &'a Node,
    shared: Arc<Shared>,
    supervisor: Option<SupervisedSpawner>,
}

impl<'a> Spawner<'a> {
    async fn new(node: &'a Node, variant: Variant, shared: &Arc<Shared>) -> Self {
        let supervisor = match variant {
            Variant::Supervised => Some(SupervisedSpawner::new(node, shared).await),
            _ => None,
        };
        Self { node, shared: shared.clone(), supervisor }
    }

    async fn spawn(&self, variant: Variant, name: &str) -> Target {
        let actor = BenchActor { shared: self.shared.clone() };
        match variant {
            Variant::Tokio => spawn_tokio(&self.shared),
            Variant::Checked => spawn_checked(&self.shared),
            Variant::Actor => Target::Actor(
                spawn_with_options(
                    &ctx(),
                    self.node.service_locator(),
                    name.to_string(),
                    NAMESPACE,
                    actor,
                    SpawnOptions::new().with_mailbox(block_mailbox()),
                )
                .await
                .unwrap_or_else(|e| panic!("spawn {name}: {e}")),
            ),
            Variant::Virtual => {
                let facets = create_facets(&["virtual_actor"], &json!({}), self.node.service_locator())
                    .await
                    .expect("virtual actor facet");
                Target::Actor(
                    spawn_with_options(
                        &ctx(),
                        self.node.service_locator(),
                        name.to_string(),
                        NAMESPACE,
                        actor,
                        SpawnOptions::new().with_facets(facets).with_mailbox(block_mailbox()),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("spawn virtual {name}: {e}")),
                )
            }
            Variant::Supervised => {
                Target::Actor(self.supervisor.as_ref().expect("supervisor").spawn(name).await)
            }
        }
    }
}

/// Creation cost of `count` targets on a node of their own, so one variant's memory does not
/// leak into the next.
async fn spawn_cost(variant: Variant, count: usize, port: u16) -> Value {
    let (node, db) = start_bench_node(port).await;
    let shared = Shared::new();
    let spawner = Spawner::new(&node, variant, &shared).await;
    let mut live = Vec::with_capacity(count);
    let mut latency = Samples::default();
    let (rss0, a0) = (rss_bytes(), allocations());
    let (_, wall, cpu) = timed(async {
        for i in 0..count {
            let t = Instant::now();
            live.push(spawner.spawn(variant, &format!("{}-spawn-{i}", variant.name())).await);
            latency.add(t.elapsed());
        }
    })
    .await;
    let (bytes, allocs) = (rss_bytes().saturating_sub(rss0), allocations() - a0);
    drop(live);
    drop(spawner);
    stop_bench_node(node, &db).await;
    json!({
        "variant": variant.name(), "count": count, "per_sec": rate(count, wall),
        "cpu_us_per_spawn": cpu * 1e6 / count as f64, "bytes_per_actor": bytes as f64 / count as f64,
        "allocs_per_spawn": allocs as f64 / count as f64, "spawn_latency": latency.summary(),
    })
}

/// Tell or ask throughput of `variant` with `senders` concurrent senders, each with its own target.
async fn operations(node: &Node, variant: Variant, ask: bool, senders: usize, total: usize) -> Value {
    let shared = Shared::new();
    let spawner = Spawner::new(node, variant, &shared).await;
    let kind = if ask { "ask" } else { "tell" };
    let mut targets = Vec::new();
    for i in 0..senders {
        targets.push(spawner.spawn(variant, &format!("{}-{kind}-{senders}-{i}", variant.name())).await);
    }
    let per = (total / senders).max(1);
    if !ask {
        shared.expect((per * senders) as u64);
    }
    let scope = Arc::new(ctx());
    let ((latencies, allocs), wall, cpu) = timed(async {
        let a0 = allocations();
        let tasks: Vec<_> = targets
            .into_iter()
            .map(|target| {
                let scope = scope.clone();
                tokio::spawn(async move {
                    let mut local = Samples::default();
                    for _ in 0..per {
                        let t = Instant::now();
                        if ask {
                            target.ask(&scope).await;
                        } else {
                            target.tell(&scope).await;
                        }
                        local.add(t.elapsed());
                    }
                    (local.0, target)
                })
            })
            .collect();
        let mut all = Vec::new();
        let mut keep = Vec::new();
        for task in tasks {
            let (samples, target) = task.await.expect("sender");
            all.extend(samples);
            keep.push(target);
        }
        if !ask {
            shared.all_handled().await;
        }
        let allocs = allocations() - a0;
        drop(keep);
        (all, allocs)
    })
    .await;
    let count = per * senders;
    let mut latency = Samples(latencies);
    drop(spawner);
    json!({
        "variant": variant.name(), "op": kind, "senders": senders, "operations": count,
        "per_sec": rate(count, wall), "cpu_us_per_op": cpu * 1e6 / count as f64,
        "allocs_per_op": allocs as f64 / count as f64, "latency": latency.summary(),
    })
}

/// Handler that parks on its first message until released, so the sender side (enqueue) and the
/// receiver side (drain) of a tell can be timed apart.
struct GateActor {
    shared: Arc<Shared>,
    gate: Arc<tokio::sync::Notify>,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl plexspaces_sdk::DeclaredFacets for GateActor {
    fn declared_facets() -> &'static [&'static str] {
        &[]
    }
}

#[async_trait::async_trait]
impl plexspaces_sdk::Actor for GateActor {
    async fn handle_message(
        &mut self,
        _ctx: &plexspaces_sdk::ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), plexspaces_sdk::BehaviorError> {
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.gate.notified().await;
        }
        self.shared.count_handled();
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_sdk::BehaviorType {
        plexspaces_sdk::BehaviorType::Custom("Gate".to_string())
    }
}

/// Splits one tell into message build, sender-side enqueue and receiver-side drain, on a queue
/// the sender never fills: the first message parks the handler, `BATCH` more queue behind it,
/// then the handler is released and drains them back to back.
async fn stages(node: &Node) -> Value {
    const BATCH: usize = 1000;
    const ROUNDS: usize = 100;
    let shared = Shared::new();
    let gate = Arc::new(tokio::sync::Notify::new());
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let actor = spawn_with_options(
        &ctx(),
        node.service_locator(),
        "stages".to_string(),
        NAMESPACE,
        GateActor { shared: shared.clone(), gate: gate.clone(), armed: armed.clone() },
        SpawnOptions::new().with_mailbox(block_mailbox()),
    )
    .await
    .expect("spawn stages actor");
    let scope = ctx();
    let (mut build, mut send, mut drain) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    for _ in 0..ROUNDS {
        let t = Instant::now();
        let messages: Vec<_> = (0..=BATCH).map(|_| message(vec![0; 16])).collect();
        build += t.elapsed();
        shared.expect(BATCH as u64 + 1);
        let mut messages = messages.into_iter();
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let t = Instant::now();
        for m in messages.by_ref() {
            actor.tell(&scope, m).await.expect("tell");
        }
        send += t.elapsed();
        let t = Instant::now();
        gate.notify_one();
        shared.all_handled().await;
        drain += t.elapsed();
    }
    let per = |d: Duration| d.as_nanos() as f64 / (ROUNDS * (BATCH + 1)) as f64;
    json!({ "build_ns": per(build), "send_ns": per(send), "drain_ns": per(drain) })
}

/// `--sections stages`: the tell split alone, repeated, for gating one change at a time.
pub(crate) async fn stages_only(port: u16) {
    let (node, db) = start_bench_node(port).await;
    for _ in 0..5 {
        let st = stages(&node).await;
        println!(
            "stages (ns/msg): send {:.0}  drain {:.0}",
            st["send_ns"].as_f64().unwrap_or(0.0),
            st["drain_ns"].as_f64().unwrap_or(0.0)
        );
    }
    stop_bench_node(node, &db).await;
}

/// Runs the section: spawn cost, then tell and ask at one and `concurrency` senders per variant.
pub(crate) async fn parity(port: u16, messages: usize, concurrency: usize, spawn_count: usize) -> Value {
    let mut spawn = Vec::new();
    for variant in Variant::ALL.into_iter().filter(|v| *v != Variant::Checked) {
        println!("parity: spawn {}", variant.name());
        spawn.push(spawn_cost(variant, spawn_count, port).await);
    }
    let (node, db) = start_bench_node(port).await;
    let mut runs = Vec::new();
    for ask in [false, true] {
        for senders in crate::sender_counts(concurrency) {
            for variant in Variant::ALL {
                println!("parity: {} {} x{senders}", if ask { "ask" } else { "tell" }, variant.name());
                let total = if ask { messages / 4 } else { messages };
                runs.push(operations(&node, variant, ask, senders, total).await);
            }
        }
    }
    let stages = stages(&node).await;
    stop_bench_node(node, &db).await;
    json!({
        "stages": stages, "queue": QUEUE, "backpressure": "BLOCK", "cpu_secs_at_end": cpu_secs(),
        "worker_threads": std::env::var("TOKIO_WORKER_THREADS").unwrap_or_else(|_| "default".into()),
        "count_allocs": cfg!(feature = "count-allocs"),
        "spawn": spawn, "operations": runs,
    })
}

/// Prints the section; `x` is the tokio floor's rate divided by the variant's.
pub(crate) fn print(section: &Value) {
    println!("\nPARITY  (same handler behind a bounded queue, BLOCK; x = tokio rate / variant rate)");
    for run in section["spawn"].as_array().into_iter().flatten() {
        println!(
            "  spawn {:<11} {:>9.0}/s  cpu {:>6.1}µs  {:>7.0} B/actor  {:>6.1} allocs",
            run["variant"].as_str().unwrap_or("?"),
            run["per_sec"].as_f64().unwrap_or(0.0),
            run["cpu_us_per_spawn"].as_f64().unwrap_or(0.0),
            run["bytes_per_actor"].as_f64().unwrap_or(0.0),
            run["allocs_per_spawn"].as_f64().unwrap_or(0.0),
        );
    }
    let st = &section["stages"];
    println!(
        "  tell stages (ns/msg): build {:.0}  send {:.0}  drain {:.0}",
        st["build_ns"].as_f64().unwrap_or(0.0),
        st["send_ns"].as_f64().unwrap_or(0.0),
        st["drain_ns"].as_f64().unwrap_or(0.0)
    );
    let runs = section["operations"].as_array().cloned().unwrap_or_default();
    for run in &runs {
        let floor = runs
            .iter()
            .find(|r| r["variant"] == "tokio" && r["op"] == run["op"] && r["senders"] == run["senders"])
            .and_then(|r| r["per_sec"].as_f64())
            .unwrap_or(0.0);
        let rate = run["per_sec"].as_f64().unwrap_or(0.0);
        println!(
            "  {:<4} x{:<2} {:<11} {:>10.0}/s {:>6.1}x  cpu {:>6.2}µs  {:>6.1} allocs  p50 {:>6.1}µs",
            run["op"].as_str().unwrap_or("?"),
            run["senders"],
            run["variant"].as_str().unwrap_or("?"),
            rate,
            if rate > 0.0 { floor / rate } else { 0.0 },
            run["cpu_us_per_op"].as_f64().unwrap_or(0.0),
            run["allocs_per_op"].as_f64().unwrap_or(0.0),
            run["latency"]["p50_us"].as_f64().unwrap_or(0.0),
        );
    }
}
