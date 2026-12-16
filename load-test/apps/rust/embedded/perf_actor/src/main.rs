// SPDX-License-Identifier: AGPL-3.0-or-later
// PerfActor — Rust embedded actor for PlexSpaces load testing.
//
// Actor kinds, selected by the instance-name prefix of the request:
//   perf-vuN     regular (pre-spawned) actor, steady-state throughput
//   virtual-vuN  virtual actor (activated on first request), activation overhead
//   durable-vuN  actor with the durability facet (in-memory SQLite journal)
//   idem-vuN     actor behind a SQLite mailbox with idempotency enabled
//
// These are the BASELINE: native Tokio actors with zero WASM overhead.
// Compare latency/throughput against WASM variants to measure sandbox cost.

use plexspaces_actor::{
    register_virtual_actor_definition, Actor as ActorTrait, ActorSpawnSpec, RequestContext,
    ServiceLocator as _,
};
use plexspaces_node::NodeBuilder;
use plexspaces_sdk::{spawn_with_storage, SqliteJournalStorage};
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn_with_facets, ActorContext,
    BehaviorError, Message, RequestContextExt, Value,
};
use serde::Deserialize;
use std::sync::Arc;
use tracing::info;

// ─── Lucas-Lehmer Mersenne prime check ────────────────────────────────────────

fn is_mersenne_prime(p: u32) -> bool {
    if p == 2 {
        return true;
    }
    if p < 2 || p > 62 {
        return false;
    }
    let mp: u128 = (1u128 << p) - 1;
    let mut s: u128 = 4;
    for _ in 0..(p - 2) {
        s = (s.wrapping_mul(s).wrapping_sub(2)) % mp;
    }
    s == 0
}

fn gradient_step(values: &[f64], lr: f64) -> Value {
    if values.is_empty() {
        return json!({ "gradient": 0.0, "count": 0 });
    }
    let n = values.len() as f64;
    let mean: f64 = values.iter().sum::<f64>() / n;
    let gradient: f64 = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    let sample: Vec<f64> = values.iter().take(3).map(|v| v - lr * (v - mean)).collect();
    json!({ "gradient": gradient, "count": values.len(), "mean": mean, "sample": sample })
}

fn parse_or_default<T: serde::de::DeserializeOwned + Default>(payload: &[u8]) -> T {
    serde_json::from_slice(payload).unwrap_or_default()
}

/// The echo every actor kind serves. `handler_us` is the time spent inside the handler, so a
/// client can split a round trip into compute (this) and coordination (the rest). An optional
/// `payload.work` field spins that many loop iterations, to model a handler that does real computation.
fn echo_reply(payload: &[u8], count: u64) -> Value {
    let started = std::time::Instant::now();
    let request: Value = serde_json::from_slice(payload).unwrap_or(json!({}));
    let work = request.pointer("/payload/work").and_then(Value::as_u64).unwrap_or(0);
    let mut acc = 0u64;
    for i in 0..work {
        acc = acc.wrapping_add(std::hint::black_box(i));
    }
    let handler_us = started.elapsed().as_nanos() as f64 / 1000.0;
    json!({ "ok": true, "echo": request, "count": count, "work_acc": acc, "handler_us": handler_us })
}

// Durable actor: the `durability` facet journals its state to the storage given at spawn time.
#[gen_server_actor(facets = ["durability"])]
struct DurablePerfActor {
    echo_count: u64,
}

impl DurablePerfActor {
    fn new() -> Self {
        DurablePerfActor { echo_count: 0 }
    }
}

#[plexspaces_handlers(gen_server)]
impl DurablePerfActor {
    #[handler("echo")]
    async fn handle_echo(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        self.echo_count += 1;
        Ok(echo_reply(&msg.payload, self.echo_count))
    }
}

// ─── Regular actor (pre-spawned, tests steady-state throughput) ───────────────

// virtual_actor facet: unknown actor IDs auto-activate on first request, deactivate when idle.
// Pre-warmed pool (perf-vuN) tests steady-state. "virtual-vuN" tests on-demand activation cost.
#[gen_server_actor(facets = ["virtual_actor"])]
struct PerfActor {
    echo_count: u64,
    compute_count: u64,
    kv_count: u64,
    shard_count: u64,
    // in-memory kv store (mirrors what WASM actors do via host-kv)
    kv_store: std::collections::HashMap<String, String>,
}

impl PerfActor {
    fn new() -> Self {
        PerfActor {
            echo_count: 0,
            compute_count: 0,
            kv_count: 0,
            shard_count: 0,
            kv_store: std::collections::HashMap::new(),
        }
    }
}

#[plexspaces_handlers(gen_server)]
impl PerfActor {
    #[handler("echo")]
    async fn handle_echo(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        self.echo_count += 1;
        Ok(echo_reply(&msg.payload, self.echo_count))
    }

    #[handler("compute")]
    async fn handle_compute(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        #[derive(Deserialize, Default)]
        struct Req { p: Option<u32> }
        let req: Req = parse_or_default(&msg.payload);
        let p = req.p.unwrap_or(7);
        let result = is_mersenne_prime(p);
        self.compute_count += 1;
        Ok(json!({ "ok": true, "p": p, "is_mersenne_prime": result, "count": self.compute_count }))
    }

    #[handler("kv_put")]
    async fn handle_kv_put(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        #[derive(Deserialize, Default)]
        struct Req { key: Option<String>, value: Option<String> }
        let req: Req = parse_or_default(&msg.payload);
        let key = req.key.unwrap_or_else(|| "perf_key".to_string());
        let value = req.value.unwrap_or_else(|| "perf_val".to_string());
        self.kv_store.insert(key.clone(), value);
        self.kv_count += 1;
        Ok(json!({ "ok": true, "key": key, "count": self.kv_count }))
    }

    #[handler("kv_get")]
    async fn handle_kv_get(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        #[derive(Deserialize, Default)]
        struct Req { key: Option<String> }
        let req: Req = parse_or_default(&msg.payload);
        let key = req.key.unwrap_or_else(|| "perf_key".to_string());
        let value = self.kv_store.get(&key).cloned();
        Ok(json!({ "ok": true, "key": key, "value": value }))
    }

    #[handler("shard_task")]
    async fn handle_shard_task(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<Value, BehaviorError> {
        #[derive(Deserialize, Default)]
        struct Req { shard_index: Option<u64>, lr: Option<f64>, values: Option<Vec<f64>> }
        let req: Req = parse_or_default(&msg.payload);
        let shard_index = req.shard_index.unwrap_or(0);
        let lr = req.lr.unwrap_or(0.01);
        let values = req.values.unwrap_or_else(|| (0..100).map(|i| i as f64).collect());
        let mut stats = gradient_step(&values, lr);
        self.shard_count += 1;
        stats["ok"] = json!(true);
        stats["shard_index"] = json!(shard_index);
        stats["count"] = json!(self.shard_count);
        Ok(stats)
    }

    #[handler("get_stats")]
    async fn handle_get_stats(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        Ok(json!({
            "ok": true,
            "echo_count": self.echo_count,
            "compute_count": self.compute_count,
            "kv_count": self.kv_count,
            "shard_count": self.shard_count,
        }))
    }
}

// Note: virtual_actor facet (on-demand activation) is tested by k6 using
// actor instance names not in the pre-warmed pool (e.g. "virtual-vuN").
// PerfActor with virtual_actor facet handles both: pre-warmed pool + on-demand.

/// Actor config for a SQLite-backed mailbox that deduplicates by idempotency key.
fn durable_mailbox_config(database_path: &str) -> plexspaces_proto::actor::v1::ActorConfig {
    use plexspaces_proto::channel::v1::{channel_config::BackendConfig, ChannelConfig, ChannelProvider, SqliteConfig};
    use plexspaces_proto::common::v1::IdempotencyConfig;
    use plexspaces_proto::mailbox::v1::MailboxConfig;
    plexspaces_proto::actor::v1::ActorConfig {
        mailbox: Some(MailboxConfig {
            channel_provider: ChannelProvider::ChannelProviderSqlite as i32,
            channel_config: Some(ChannelConfig {
                provider: ChannelProvider::ChannelProviderSqlite as i32,
                backend_config: Some(BackendConfig::Sqlite(SqliteConfig {
                    database_path: database_path.to_string(),
                    table_name: "channel_messages".to_string(),
                    wal_mode: true,
                })),
                ..Default::default()
            }),
            idempotency: Some(IdempotencyConfig { enabled: true, ..Default::default() }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

// ─── Entry point ──────────────────────────────────────────────────────────────

/// Allocation-site profile (`dhat-heap.json`), written when the profiler drops at the end of main.
#[cfg(feature = "heap-profile")]
#[global_allocator]
static GLOBAL: dhat::Alloc = dhat::Alloc;

#[tokio::main]
async fn main() {
    #[cfg(feature = "heap-profile")]
    let _heap_profiler = dhat::Profiler::new_heap();
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(8091);

    // PERF_MAX_WS_SESSIONS raises the per-tenant and per-node `/ws` admission caps (security
    // defaults 256 and 4096) so a capacity run measures memory, not the cap. Unset keeps them.
    let mut builder = NodeBuilder::new("perf-embedded-node")
        .with_listen_addr(format!("0.0.0.0:{port}"))
        .with_clustering_enabled(false);
    if let Some(limit) = std::env::var("PERF_MAX_WS_SESSIONS").ok().and_then(|s| s.parse::<u32>().ok()) {
        builder = builder.with_max_thin_sessions(limit, limit);
    }
    let node = builder.build_started().await;

    let ctx = RequestContext::new_without_auth("default".to_string(), "perf-embedded".to_string());
    let sl = node.service_locator();

    let warm_count = std::env::var("PERF_WARM_COUNT")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10);

    // Pre-spawn regular actors (known IDs, warm mailboxes)
    for i in 0..warm_count {
        let actor_name = format!("perf-vu{i}");
        spawn_with_facets(&ctx, sl.clone(), actor_name, "perf-embedded", PerfActor::new(), vec![])
            .await
            .unwrap_or_else(|e| panic!("failed to pre-spawn perf actor {i}: {e}"));
    }

    // Durable actors (`durable-vuN`): journaled to an in-memory SQLite journal.
    let storage: Arc<dyn plexspaces_sdk::JournalStorage> = Arc::new(
        SqliteJournalStorage::new(":memory:").await.expect("in-memory journal storage"),
    );
    for i in 0..warm_count {
        spawn_with_storage(
            &ctx, sl.clone(), format!("durable-vu{i}"), "perf-embedded",
            DurablePerfActor::new(), storage.clone(),
        )
        .await
        .unwrap_or_else(|e| panic!("failed to pre-spawn durable actor {i}: {e}"));
    }

    // Register the behavior in the node's registry so the factory can instantiate PerfActor
    // on demand for virtual actor activation (unknown instance names like "virtual-vuN").
    sl.get_behavior_registry()
        .await
        .expect("node has a behavior registry")
        .register_simple(&ctx, "perf-embedded", "gen_server", || async {
            Ok(Box::new(PerfActor::new()) as Box<dyn ActorTrait>)
        })
        .await
        .unwrap_or_else(|e| panic!("failed to register the behavior: {e}"));

    // Durable-mailbox actors (`idem-vuN`): SQLite-backed mailbox with idempotency on, so a
    // message with the same key is delivered once and survives a restart.
    let mailbox_db = format!("/tmp/perf-mailbox-{}.db", ulid::Ulid::new());
    let factory = sl.get_actor_factory().await.expect("actor factory");
    for i in 0..warm_count {
        let spec = ActorSpawnSpec {
            identity: Some(plexspaces_proto::common::v1::ActorIdentity {
                name: format!("idem-vu{i}"),
                actor_type: "gen_server".to_string(),
            }),
            namespace: "perf-embedded".to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            config: Some(durable_mailbox_config(&mailbox_db)),
            ..Default::default()
        };
        factory
            .spawn_actor(&ctx, &spec, vec![])
            .await
            .unwrap_or_else(|e| panic!("failed to pre-spawn durable-mailbox actor {i}: {e}"));
    }

    // PERF_MAX_VIRTUAL_POOL: max live virtual actor instances per type (LRU eviction limit).
    // 0 = unlimited (no eviction, actors accumulate until OOM — use for regular capacity test).
    // Default 0 (unlimited) so lifecycle and capacity tests both see full scale.
    // Set to a large value (e.g. 200000) for virtual capacity test to bound RSS while still
    // demonstrating hundreds of thousands of unique actor activations.
    let max_virtual_pool: u32 = std::env::var("PERF_MAX_VIRTUAL_POOL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // Register "gen_server" as a virtual actor type so the HTTP routing layer
    // auto-activates any unknown instance name on first request (e.g. "virtual-vuN").
    if let Some(mgr) = sl.virtual_actor_manager().await {
        let mut spec = ActorSpawnSpec::default();
        spec.identity = Some(Default::default());
        if let Some(identity) = spec.identity.as_mut() {
            identity.actor_type = "gen_server".to_string();
        }
        spec.namespace = "perf-embedded".to_string();
        spec.tenant_id = ctx.tenant_id().to_string();
        spec.facets = vec![Default::default()];
        spec.facets[0].r#type = "virtual_actor".to_string();
        spec.facets[0].config.insert("idle_timeout".to_string(), "10m".to_string());
        spec.facets[0].config.insert("activation_strategy".to_string(), "eager".to_string());
        register_virtual_actor_definition(&mgr, spec)
            .await
            .unwrap_or_else(|e| panic!("failed to register virtual actor type: {e}"));

        // 0 = unlimited: use u32::MAX sentinel so LRU tracking still has a finite cap field.
        let effective_cap = if max_virtual_pool == 0 { u32::MAX } else { max_virtual_pool };
        mgr.set_max_pool_per_actor_type(effective_cap).await;
        info!("Virtual actor pool cap set to {} (0 = unlimited)", max_virtual_pool);
    }

    info!("PerfActor embedded node ready on port {port}");
    info!("  Pre-warmed actors:   POST .../perf-embedded/perf-vuN:gen_server/ask");
    info!("  Virtual (on-demand): POST .../perf-embedded/virtual-vuN:gen_server/ask  (auto-activates)");
    info!("  max_virtual_pool={max_virtual_pool}  warm_count={warm_count}");

    tokio::signal::ctrl_c().await.ok();
    node.shutdown(std::time::Duration::from_secs(5)).await;
}
