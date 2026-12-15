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
//
// Output: a table on stdout and, with `--out FILE`, the same numbers as JSON (read by
// load-test/reports/report.py). Every number is measured on this process: latencies with
// `Instant`, memory from the process RSS (`ps`), CPU from the process CPU time (`ps`).

use async_trait::async_trait;
use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, ServiceLocator as _};
use plexspaces_channel::mailbox::{create_idempotency_store, mailbox_config_default, Mailbox};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::common::v1::{IdempotencyConfig, Message};
use plexspaces_proto::node::v1::{OutboxRuntimeConfig, ReleaseSpec, RuntimeConfig};
use plexspaces_sdk::{spawn_with_facets, ActorRef, RequestContext, RequestContextExt};
use plexspaces_service_traits::ActorId;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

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
        let handled = self.shared.handled.fetch_add(1, Ordering::SeqCst) + 1;
        if handled >= self.shared.target.load(Ordering::SeqCst) {
            self.shared.done.notify_one();
        }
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
    json!({ "baseline_rss_mb": 0, "levels": rows, "mailbox": mailbox_footprint().await })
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

async fn tell(node: &Node, messages: usize, concurrency: usize) -> Value {
    let mut runs = Vec::new();
    for senders in [1, concurrency] {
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
                                    Err(e) if format!("{e:?}").contains("MailboxFull") => {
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

async fn ask(node: &Node, messages: usize, concurrency: usize) -> Value {
    let mut runs = Vec::new();
    for askers in [1, concurrency] {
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
    println!();
}

#[tokio::main]
async fn main() {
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

    if wants("footprint") || wants("tell") || wants("ask") {
        // Its own database, so the benchmark never touches the developer's ~/plexspaces.
        let db = format!("/tmp/actor-bench-{}.db", ulid::Ulid::new());
        let node: Node = NodeBuilder::new("bench-node")
            .with_shared_db_connection_string(db.clone())
            .with_listen_addr(format!("127.0.0.1:{}", options.port))
            .with_clustering_enabled(false)
            .build_started()
            .await;
        node.wait_ready().await.expect("node ready");
        report.insert("node_idle_rss_mb".into(), json!(rss_bytes() as f64 / 1_048_576.0));
        if wants("tell") {
            report.insert("tell".into(), tell(&node, options.messages, options.concurrency).await);
        }
        if wants("ask") {
            report.insert("ask".into(), ask(&node, options.messages, options.concurrency).await);
        }
        if wants("footprint") {
            report.insert("footprint".into(), footprint(&node, &options.actors, options.max_rss_mb).await);
        }
        let _ = node.shutdown(Duration::from_secs(10)).await;
        let _ = std::fs::remove_file(&db);
    }
    if wants("idempotency") {
        report.insert("idempotency".into(), idempotency(options.messages).await);
    }
    if wants("outbox") {
        report.insert("outbox".into(), outbox(options.port + 1, options.messages).await);
    }

    let report = Value::Object(report);
    print_report(&report);
    if let Some(path) = options.out {
        std::fs::write(&path, serde_json::to_string_pretty(&report).expect("json")).expect("write --out");
        println!("JSON: {path}");
    }
}
