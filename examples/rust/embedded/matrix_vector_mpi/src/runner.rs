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

//! Orchestration of one distributed matrix-vector multiplication
//!
//! The workers are a framework shard group created through the SDK shard-group client. The
//! master scatters rows and broadcasts the vector through the scoped TupleSpace, casts `Compute`
//! to every shard, and then calls the framework barrier: it returns once every shard has
//! processed everything sent to it, so no polling or timing assumption is needed before the
//! gather.

use crate::metrics::ComputeMetrics;
use crate::mpi_ops::{broadcast_vector, gather_results, scatter_rows};
use crate::worker_actor::WorkerActor;
use crate::MatrixVectorConfig;
use anyhow::{anyhow, Context, Result};
use plexspaces_actor::behavior_factory::BehaviorFactoryError;
use plexspaces_actor::{Actor, ServiceLocator};
use plexspaces_proto::actor::v1::PartitionStrategy;
use plexspaces_sdk::{cast_message, json, RequestContext, RequestContextExt, ShardGroupClientLocal, ShardGroupClientTrait};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Tenant that owns the shard group and its tuples.
pub const TENANT: &str = "mpi";
/// Namespace that owns the shard group and its tuples.
pub const NAMESPACE: &str = "matrix-vector";
/// Behavior name the worker shards are created from.
pub const WORKER_ACTOR_TYPE: &str = "matrix_vector_worker";
/// Shard group holding the workers.
pub const GROUP_ID: &str = "matrix-vector-workers";
/// Barrier that closes the compute phase.
pub const COMPUTE_BARRIER: &str = "compute";

/// Register the worker behavior in the node's behavior registry so that the framework can
/// create the shards of the worker group. Each shard created gets the next worker id.
pub async fn register_worker_behavior(service_locator: &Arc<dyn ServiceLocator>) -> Result<()> {
    let registry = service_locator
        .get_behavior_registry()
        .await
        .ok_or_else(|| anyhow!("the service locator has no behavior registry"))?;
    let next_worker_id = Arc::new(AtomicUsize::new(0));
    // The registry is keyed by the scope the shard group spawns in.
    let scope = RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string());
    registry
        .register_simple(&scope, "matrix_vector_mpi", WORKER_ACTOR_TYPE, move || {
            let worker_id = next_worker_id.fetch_add(1, Ordering::SeqCst);
            async move { Ok::<_, BehaviorFactoryError>(Box::new(WorkerActor::new(worker_id)) as Box<dyn Actor>) }
        })
        .await
        .map_err(|e| anyhow!("failed to register the worker behavior: {e}"))?;
    Ok(())
}

/// Compute `A x` on a shard group of `config.num_workers` workers.
///
/// Returns the product and the measured per-phase timings. Compute time is the longest
/// per-worker compute (the critical path of the parallel phase); barrier time is the rest of
/// the dispatch-to-barrier wall time.
pub async fn multiply(
    service_locator: Arc<dyn ServiceLocator>,
    config: &MatrixVectorConfig,
    matrix: &[Vec<f64>],
    vector: &[f64],
) -> Result<(Vec<f64>, ComputeMetrics)> {
    config.validate().map_err(|e| anyhow!(e))?;
    register_worker_behavior(&service_locator).await?;

    let ctx = RequestContext::new_without_auth(TENANT.to_string(), NAMESPACE.to_string());
    let space = service_locator
        .get_tuplespace_factory()
        .await
        .ok_or_else(|| anyhow!("node has no tuple space factory"))?
        .space(TENANT, NAMESPACE);
    let actor_service = service_locator
        .get_actor_service()
        .await
        .context("node has no actor service")?;
    let mut shard_groups = ShardGroupClientLocal::new(service_locator.clone(), TENANT, NAMESPACE).await?;

    let group = shard_groups
        .create_shard_group(
            GROUP_ID.to_string(),
            WORKER_ACTOR_TYPE.to_string(),
            config.num_workers as u32,
            PartitionStrategy::PartitionStrategyHash,
            None,
        )
        .await
        .context("failed to create worker shard group")?;

    let mut metrics = ComputeMetrics::new(config.num_rows, config.num_cols, config.num_workers);

    let started = Instant::now();
    scatter_rows(space.as_ref(), matrix, config.num_workers).await?;
    metrics.record_scatter(started.elapsed());

    let started = Instant::now();
    broadcast_vector(space.as_ref(), vector).await?;
    metrics.record_broadcast(started.elapsed());

    // Cast Compute to every shard, then wait on the framework barrier: it is acknowledged by
    // each shard only after it has processed the Compute message ahead of it in its mailbox.
    let started = Instant::now();
    for shard_actor_id in &group.shard_actor_ids {
        let mut compute = cast_message(json!({ "action": "Compute" }));
        compute.receiver_id = shard_actor_id.clone();
        actor_service
            .send(&ctx, shard_actor_id, compute)
            .await
            .map_err(|e| anyhow!("failed to send Compute to {shard_actor_id}: {e}"))?;
    }
    let barrier = shard_groups
        .barrier(GROUP_ID.to_string(), COMPUTE_BARRIER.to_string(), 0, 0)
        .await
        .context("compute barrier failed")?;
    let dispatch_to_barrier = started.elapsed();
    if barrier.arrived_shards as usize != config.num_workers {
        return Err(anyhow!(
            "only {} of {} workers reached the barrier (missing: {:?})",
            barrier.arrived_shards,
            config.num_workers,
            barrier.missing_shard_ids
        ));
    }

    let started = Instant::now();
    let gathered = gather_results(space.as_ref(), config.num_workers).await?;
    metrics.record_gather(started.elapsed());

    metrics.record_compute(gathered.max_compute_time);
    metrics.record_barrier(dispatch_to_barrier.saturating_sub(gathered.max_compute_time));

    Ok((gathered.values, metrics))
}
