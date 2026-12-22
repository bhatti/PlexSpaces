// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Hot-path microbenchmarks of the actor registry and actor identity (Criterion).
//!
//! Run with: `cargo bench -p plexspaces-services --bench routing_bench`
//!
//! The registry is built the way production builds it (`ActorRegistry::new` over an in-memory
//! object registry) and filled with 1 000, 10 000 and 100 000 actors, so every number shows how
//! the cost grows with the actor count. Each benchmark is async (`to_async` on one Tokio
//! runtime), never a `block_on` inside a benchmark closure.
//!
//! Not benchmarked here, and why: local `tell`/`ask` and virtual-actor routing go through a
//! full node, whose service locator uses `block_in_place`/`block_on` on some paths
//! (`service_locator/trait_impl.rs`). Those paths panic or deadlock under a benchmark closure,
//! so they are measured in-process by `actor_bench` (`--sections tell,ask`) and end to end by
//! `cargo test -p plexspaces-services --test routing_latency_tests -- --ignored --nocapture`.

use async_trait::async_trait;
use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use plexspaces_actor::{
    in_memory_object_registry, ActorId, ActorQuotaLimits, ActorRegistrationParams, ActorRegistry,
    MessageSender, NoMetricScopes, RequestContext, RequestContextExt,
};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::node::v1::ActorQuota;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::runtime::Runtime;

const SIZES: [usize; 3] = [1_000, 10_000, 100_000];
const NAMESPACE: &str = "bench";
const NODE: &str = "bench-node";
/// Lookups issued per task in the concurrent benchmark.
const LOOKUPS_PER_TASK: usize = 256;
const TASKS: usize = 8;

/// The registry stores senders; none of these benchmarks send, so the sender does nothing.
struct NullSender;

#[async_trait]
impl MessageSender for NullSender {
    async fn tell(
        &self,
        _ctx: &RequestContext,
        _message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn ctx() -> RequestContext {
    RequestContext::new_without_auth("bench".to_string(), NAMESPACE.to_string())
}

fn actor_id(i: usize) -> ActorId {
    ActorId::new(format!("actor-{i}"), "gen_server", NAMESPACE, NODE).expect("valid actor id")
}

fn params(id: ActorId) -> ActorRegistrationParams {
    ActorRegistrationParams {
        actor_id: id,
        sender: Arc::new(NullSender),
        actor_type: "gen_server".to_string(),
        config: None,
        instance: None,
        behavior_kind: None,
    }
}

/// A registry holding `count` actors of one tenant, with a tenant cap above the largest size.
async fn registry_with(count: usize) -> Arc<ActorRegistry> {
    let quota = ActorQuota {
        default_max_actors: 1_000_000,
        ..Default::default()
    };
    let registry = ActorRegistry::new(
        NODE.to_string(),
        in_memory_object_registry().await,
        Arc::new(NoMetricScopes),
    )
    .with_actor_quota(ActorQuotaLimits::from_config(Some(&quota)).expect("quota"));
    let registry = Arc::new(registry);
    let ctx = ctx();
    for i in 0..count {
        registry
            .register_actor(&ctx, params(actor_id(i)))
            .await
            .expect("register");
    }
    registry
}

fn bench_registry(c: &mut Criterion) {
    let runtime = Runtime::new().expect("runtime");
    let mut group = c.benchmark_group("actor_registry");
    for size in SIZES {
        let registry = runtime.block_on(registry_with(size));
        let ctx = ctx();
        let hit = actor_id(size / 2);
        let miss = actor_id(size + 1);

        group.throughput(Throughput::Elements(1));
        group.bench_with_input(BenchmarkId::new("lookup_hit", size), &size, |b, _| {
            b.to_async(&runtime)
                .iter(|| async { black_box(registry.lookup_actor(&ctx, black_box(&hit)).await) });
        });
        group.bench_with_input(BenchmarkId::new("lookup_miss", size), &size, |b, _| {
            b.to_async(&runtime)
                .iter(|| async { black_box(registry.lookup_actor(&ctx, black_box(&miss)).await) });
        });

        // Read-lock contention: TASKS tasks look up at once, as concurrent requests do.
        group.throughput(Throughput::Elements((TASKS * LOOKUPS_PER_TASK) as u64));
        group.bench_with_input(
            BenchmarkId::new("lookup_concurrent", size),
            &size,
            |b, _| {
                b.to_async(&runtime).iter(|| async {
                    let tasks: Vec<_> = (0..TASKS)
                        .map(|t| {
                            let (registry, ctx) = (Arc::clone(&registry), ctx.clone());
                            let id = actor_id((size / TASKS) * t);
                            tokio::spawn(async move {
                                for _ in 0..LOOKUPS_PER_TASK {
                                    black_box(registry.lookup_actor(&ctx, &id).await);
                                }
                            })
                        })
                        .collect();
                    for task in tasks {
                        task.await.expect("lookup task");
                    }
                });
            },
        );
        group.throughput(Throughput::Elements(1));

        // The spawn path's registry cost at this population: one register plus one unregister.
        let next = AtomicU64::new(size as u64);
        group.bench_with_input(
            BenchmarkId::new("register_unregister", size),
            &size,
            |b, _| {
                b.to_async(&runtime).iter(|| async {
                    let id = actor_id(next.fetch_add(1, Ordering::Relaxed) as usize);
                    registry
                        .register_actor(&ctx, params(id.clone()))
                        .await
                        .expect("register");
                    registry
                        .unregister_with_cleanup(&ctx, &id)
                        .await
                        .expect("unregister");
                });
            },
        );
    }
    group.finish();
}

fn bench_actor_id(c: &mut Criterion) {
    let id = actor_id(42);
    let canonical = id.to_string();
    let mut group = c.benchmark_group("actor_id");
    group.bench_function("from_canonical", |b| {
        b.iter(|| black_box(ActorId::from_canonical(black_box(&canonical)).expect("canonical")));
    });
    group.bench_function("clone", |b| b.iter(|| black_box(black_box(&id).clone())));
    group.finish();
}

criterion_group!(benches, bench_registry, bench_actor_id);
criterion_main!(benches);
