// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Passivation section: what a virtual actor's first message costs after it was passivated.
//
// A type registered with a short idle timeout gets `ACTORS` instances. Each is asked once warm,
// left idle until a passivation pass stops them all, then asked again: that ask has to
// reactivate the actor (behavior factory, state, facets, loop task) before the handler runs.
// A third ask shows the cost has returned to the warm path.

use crate::{message, rss_bytes, start_bench_node, stop_bench_node, BenchActor, Samples, Shared, NAMESPACE, TENANT};
use plexspaces_actor::{RequestContext, RequestContextExt as _, ServiceLocator as _};
use plexspaces_journaling::{virtual_actor_facet_to_lifecycle_facet, VirtualActorFacet};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Facet};
use plexspaces_service_traits::ActorId;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CLASS: &str = "BenchVirtual";
const NODE_ID: &str = "bench-node";
const IDLE_TIMEOUT: &str = "1s";
const ACTORS: usize = 500;

/// Starts a node with the benchmark class registered and `actors` lazy instances of it
/// registered (none active) under the per-type pool limit `pool_limit`.
async fn start_with_instances(
    port: u16,
    actors: usize,
    pool_limit: u32,
) -> (
    Arc<plexspaces_node::Node>,
    String,
    RequestContext,
    Arc<plexspaces_actor::VirtualActorManager>,
    Vec<ActorId>,
) {
    let (node, db) = start_bench_node(port).await;
    let locator = node.service_locator();
    let scope = RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string());
    let shared = Shared::new();
    {
        let shared = shared.clone();
        locator
            .get_behavior_registry()
            .await
            .expect("behavior registry")
            .register_simple(&scope, NAMESPACE, CLASS.to_string(), move || {
                let shared = shared.clone();
                async move { Ok(Box::new(BenchActor { shared }) as Box<dyn plexspaces_actor::Actor>) }
            })
            .await
            .expect("register class");
    }
    let manager = locator.virtual_actor_manager().await.expect("virtual actor manager");
    manager.set_max_pool_per_actor_type(pool_limit).await;
    let facet = Facet {
        r#type: "virtual_actor".to_string(),
        config: [("idle_timeout", IDLE_TIMEOUT), ("activation_strategy", "lazy")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Default::default()
    };
    manager
        .register_virtual_actor_definition(ActorSpawnSpec {
            identity: Some(ActorIdentity { name: String::new(), actor_type: CLASS.to_string() }),
            namespace: NAMESPACE.to_string(),
            tenant_id: TENANT.to_string(),
            facets: vec![facet],
            ..Default::default()
        })
        .await
        .expect("type registration");
    let ids: Vec<ActorId> =
        (0..actors).map(|i| ActorId::new(format!("virt-{i}"), CLASS, NAMESPACE, NODE_ID).expect("actor id")).collect();
    for id in &ids {
        let lifecycle = VirtualActorFacet::new(json!({ "idle_timeout": IDLE_TIMEOUT, "activation_strategy": "lazy" }), 100)
            .expect("facet config");
        manager
            .register(
                &scope,
                id.clone(),
                Arc::new(tokio::sync::RwLock::new(virtual_actor_facet_to_lifecycle_facet(lifecycle))),
                ActorSpawnSpec {
                    identity: Some(ActorIdentity { name: id.name().to_string(), actor_type: CLASS.to_string() }),
                    tenant_id: TENANT.to_string(),
                    namespace: NAMESPACE.to_string(),
                    ..Default::default()
                },
            )
            .await
            .expect("instance registration");
    }
    (node, db, scope, manager, ids)
}

pub(crate) async fn passivation(port: u16) -> Value {
    let (node, db, scope, manager, ids) = start_with_instances(port, ACTORS, ACTORS as u32 * 2).await;
    let locator = node.service_locator();
    let registry = locator.actor_registry().await.expect("actor registry");
    let ask = |id: &ActorId| {
        let (registry, scope, id) = (registry.clone(), scope.clone(), id.clone());
        async move {
            let t = Instant::now();
            registry.ask(&scope, &id, message(vec![0; 16]), Duration::from_secs(30)).await.expect("ask");
            t.elapsed()
        }
    };
    let (mut cold, mut warm, mut after, mut again) =
        (Samples::default(), Samples::default(), Samples::default(), Samples::default());
    let rss_dormant = rss_bytes();
    for id in &ids {
        cold.add(ask(id).await);
    }
    let rss_live = rss_bytes();
    for id in &ids {
        warm.add(ask(id).await);
    }
    // The pass stops only actors idle for the whole timeout; wait it out once for all of them.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    let factory = locator.get_actor_factory().await.expect("actor factory");
    let passivated = manager.run_passivation_pass(&factory).await.len();
    assert_eq!(passivated, ACTORS, "every idle instance is passivated");
    let rss_passivated = rss_bytes();
    for id in &ids {
        after.add(ask(id).await);
    }
    for id in &ids {
        again.add(ask(id).await);
    }
    stop_bench_node(node, &db).await;
    json!({
        "actors": ACTORS,
        "first_ask_ever": cold.summary(),
        "warm_ask": warm.summary(),
        "first_ask_after_passivation": after.summary(),
        "ask_after_reactivation": again.summary(),
        "rss_live_minus_dormant_bytes_per_actor": rss_live.saturating_sub(rss_dormant) as f64 / ACTORS as f64,
        "rss_passivated_minus_live_bytes": rss_passivated as i64 - rss_live as i64,
    })
}

pub(crate) fn print(section: &Value) {
    println!("\nPASSIVATION  ({} virtual actors, idle timeout {IDLE_TIMEOUT})", section["actors"]);
    for key in ["first_ask_ever", "warm_ask", "first_ask_after_passivation", "ask_after_reactivation"] {
        println!(
            "  {:<28} p50 {:>8.1}µs  p99 {:>8.1}µs",
            key,
            section[key]["p50_us"].as_f64().unwrap_or(0.0),
            section[key]["p99_us"].as_f64().unwrap_or(0.0)
        );
    }
}

/// Active-instance counts at which the cold activation of one more actor is measured.
const ACTIVATION_SCALES: [usize; 3] = [100, 1_000, 10_000];

/// Cold activation cost as the number of active actors of one type grows.
///
/// Every actor is asked once, in order, so each ask activates an actor while all the earlier ones
/// are still active. The cost of the last `WINDOW` activations is the cost with about `n` active;
/// it must stay flat as `n` grows.
pub(crate) async fn activation(port: u16) -> Value {
    const WINDOW: usize = 100;
    let mut scales = Vec::new();
    for (i, &actors) in ACTIVATION_SCALES.iter().enumerate() {
        let (node, db, scope, _manager, ids) = start_with_instances(port + i as u16, actors, actors as u32 * 2).await;
        let registry = node.service_locator().actor_registry().await.expect("actor registry");
        let mut at_scale = Samples::default();
        for (n, id) in ids.iter().enumerate() {
            let t = Instant::now();
            registry.ask(&scope, id, message(vec![0; 16]), Duration::from_secs(30)).await.expect("ask");
            if n + WINDOW >= actors {
                at_scale.add(t.elapsed());
            }
        }
        stop_bench_node(node, &db).await;
        scales.push(json!({ "active": actors, "cold_activation": at_scale.summary() }));
    }
    // The default pool with its type full: every cold ask also evicts the least recently used
    // instance, so this is the cost of the eviction scan at the limit.
    let (node, db, scope, _manager, ids) =
        start_with_instances(port + ACTIVATION_SCALES.len() as u16, 2 * AT_LIMIT, AT_LIMIT as u32).await;
    let registry = node.service_locator().actor_registry().await.expect("actor registry");
    let mut at_limit = Samples::default();
    for (n, id) in ids.iter().enumerate() {
        let t = Instant::now();
        registry.ask(&scope, id, message(vec![0; 16]), Duration::from_secs(30)).await.expect("ask");
        if n >= AT_LIMIT && n < AT_LIMIT + WINDOW {
            at_limit.add(t.elapsed());
        }
    }
    stop_bench_node(node, &db).await;
    json!({
        "scales": scales,
        "at_limit": { "pool_limit": AT_LIMIT, "cold_activation": at_limit.summary() },
    })
}

/// Pool limit of the at-limit activation case; the type has twice as many instances.
const AT_LIMIT: usize = 10_000;

pub(crate) fn print_activation(section: &Value) {
    println!("\nACTIVATION  (cold ask with N actors of one type already active)");
    for scale in section["scales"].as_array().into_iter().flatten() {
        println!(
            "  active {:>6}  p50 {:>9.1}µs  p99 {:>9.1}µs",
            scale["active"],
            scale["cold_activation"]["p50_us"].as_f64().unwrap_or(0.0),
            scale["cold_activation"]["p99_us"].as_f64().unwrap_or(0.0)
        );
    }
    let at_limit = &section["at_limit"];
    println!(
        "  at the pool limit of {}  p50 {:>9.1}µs  p99 {:>9.1}µs  (each ask also evicts)",
        at_limit["pool_limit"],
        at_limit["cold_activation"]["p50_us"].as_f64().unwrap_or(0.0),
        at_limit["cold_activation"]["p99_us"].as_f64().unwrap_or(0.0)
    );
}

/// Lazy virtual actors spawned through the production path (`spawn_with_facets`), the way an
/// application creates per-node actors: RSS and, with `--features heap-profile`, live heap bytes
/// per passive actor. The node is leaked so the heap profile written at exit still holds the
/// registrations, grouped by allocation site.
pub(crate) async fn footprint_passive(port: u16, actors: usize) -> Value {
    let (node, _db) = start_bench_node(port).await;
    let node = Box::leak(Box::new(node));
    let locator = node.service_locator();
    let scope = RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string());
    let shared = Shared::new();
    locator
        .get_behavior_registry()
        .await
        .expect("behavior registry")
        .register_simple(&scope, NAMESPACE, CLASS.to_string(), move || {
            let shared = shared.clone();
            async move { Ok(Box::new(BenchActor { shared }) as Box<dyn plexspaces_actor::Actor>) }
        })
        .await
        .expect("register class");
    locator
        .virtual_actor_manager()
        .await
        .expect("virtual actor manager")
        .set_max_pool_per_actor_type(u32::MAX)
        .await;

    let rss_before = rss_bytes();
    let heap_before = live_heap_bytes();
    for i in 0..actors {
        let facet = VirtualActorFacet::new(json!({ "idle_timeout": "5m", "activation_strategy": "lazy" }), 100)
            .expect("facet config");
        plexspaces_sdk::spawn_with_facets(
            &scope,
            locator.clone(),
            format!("node-{i}"),
            NAMESPACE,
            BenchActor { shared: Shared::new() },
            vec![Box::new(facet)],
        )
        .await
        .expect("lazy spawn");
    }
    let rss_after = rss_bytes();
    let heap_after = live_heap_bytes();
    json!({
        "actors": actors,
        "rss_bytes_per_actor": rss_after.saturating_sub(rss_before) as f64 / actors as f64,
        "heap_bytes_per_actor": heap_after.map(|after| after.saturating_sub(heap_before.unwrap_or(0)) as f64 / actors as f64),
    })
}

/// Live heap bytes of the allocation-site profiler; `None` in builds without `heap-profile`.
fn live_heap_bytes() -> Option<u64> {
    #[cfg(feature = "heap-profile")]
    {
        Some(dhat::HeapStats::get().curr_bytes as u64)
    }
    #[cfg(not(feature = "heap-profile"))]
    {
        None
    }
}

pub(crate) fn print_footprint_passive(section: &Value) {
    println!("\nPASSIVE FOOTPRINT  ({} lazy virtual actors, production spawn path)", section["actors"]);
    println!("  RSS  {:>8.0} B/actor", section["rss_bytes_per_actor"].as_f64().unwrap_or(0.0));
    match section["heap_bytes_per_actor"].as_f64() {
        Some(heap) => println!("  heap {heap:>8.0} B/actor (live, from the heap profile)"),
        None => println!("  heap (build with --no-default-features --features heap-profile for per-site bytes)"),
    }
}
