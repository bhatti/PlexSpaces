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

//! What this node reports about itself: the metrics snapshot (also used by the dashboard) and
//! its resource capacity.

use std::sync::Arc;

use plexspaces_actor::{
    overlay_node_operational_counters_from_exposition, ProcessResourceSampler, ServiceLocator,
};
use plexspaces_proto::node::v1::{NodeCapacity, NodeMetrics};

use super::service::NodeServiceImpl;
use crate::host_metrics::HostMetricsSampler;
use crate::node_registry::list_registered_nodes;

/// Sysinfo snapshot plus Prometheus operational counters for this process (same pipeline as gRPC `GetMetrics`).
///
/// `memory_available_bytes` is the host's memory not in use (see [`host_memory_available_bytes`]).
pub async fn snapshot_local_node_metrics(
    service_locator: Arc<dyn ServiceLocator>,
    local_node_id: String,
    uptime_seconds: u64,
    memory_available_bytes: u64,
    process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,
) -> NodeMetrics {
    let process_snapshot = process_sampler
        .lock()
        .expect("process metrics sampler lock poisoned")
        .sample();

    let active_actors = if let Some(actor_registry) = service_locator.actor_registry().await {
        actor_registry.live_actor_count().await as u32
    } else {
        0
    };

    let connected_nodes = connected_node_count(service_locator.as_ref()).await;

    let cluster_name = if let Some(config) = service_locator.get_node_config().await {
        config.cluster_name.clone()
    } else {
        String::new()
    };

    let mut m = NodeMetrics {
        memory_used_bytes: process_snapshot.memory_used_bytes,
        memory_available_bytes,
        cpu_usage_percent: process_snapshot.cpu_usage_percent,
        uptime_seconds,
        messages_routed: 0,
        local_deliveries: 0,
        remote_deliveries: 0,
        failed_deliveries: 0,
        active_actors,
        connected_nodes,
        shard_groups_created: 0,
        shard_messages_sent: 0,
        shard_messages_received: 0,
        shard_operations_total: 0,
        shard_operations_failed: 0,
        node_id: local_node_id.clone(),
        cluster_name,
    };
    if let Some(renderer) = service_locator.get_metrics_prometheus_renderer().await {
        let text = renderer.render_prometheus_text();
        overlay_node_operational_counters_from_exposition(&text, local_node_id.as_str(), &mut m);
    }
    m
}

/// Host memory not in use (total minus used) from the sampler's snapshot; 0 when the host
/// cannot be sampled.
pub async fn host_memory_available_bytes(sampler: &Arc<HostMetricsSampler>) -> u64 {
    sampler.snapshot_async().await.map_or(0, |snapshot| {
        snapshot
            .memory
            .total_bytes
            .saturating_sub(snapshot.memory.used_bytes)
    })
}

/// Nodes the registry lists (capped at 1000); 0 when there is no registry or listing fails.
async fn connected_node_count(service_locator: &dyn ServiceLocator) -> u32 {
    if let Some(node_registry) = service_locator.get_node_registry().await {
        let ctx = service_locator
            .request_context_for_system_operations()
            .await;
        match list_registered_nodes(node_registry.as_ref(), &ctx).await {
            Ok(nodes) => nodes.len() as u32,
            Err(_) => 0,
        }
    } else {
        0
    }
}

impl NodeServiceImpl {
    /// Calculate node capacity
    pub(super) async fn calculate_capacity_internal(&self) -> NodeCapacity {
        use plexspaces_proto::common::v1::ResourceSpec;
        use sysinfo::{Disks, System};

        let mut sys = System::new_all();
        sys.refresh_all();

        // Total resources
        let total_memory_bytes = sys.total_memory();
        let total_cpu_cores = sys.cpus().len() as f64;

        let disks = Disks::new_with_refreshed_list();
        let total_disk_bytes: u64 = disks.iter().map(|d| d.total_space()).sum();

        let total_resources = ResourceSpec {
            cpu_cores: total_cpu_cores,
            memory_bytes: total_memory_bytes,
            disk_bytes: total_disk_bytes,
            gpu_count: 0,
            gpu_type: String::new(),
        };

        // Allocated resources - would need to track actor resource usage
        let allocated_resources = ResourceSpec {
            cpu_cores: 0.0,
            memory_bytes: 0,
            disk_bytes: 0,
            gpu_count: 0,
            gpu_type: String::new(),
        };

        // Available resources
        let available_resources = ResourceSpec {
            cpu_cores: total_cpu_cores,
            memory_bytes: total_memory_bytes,
            disk_bytes: total_disk_bytes,
            gpu_count: 0,
            gpu_type: String::new(),
        };

        NodeCapacity {
            total: Some(total_resources),
            allocated: Some(allocated_resources),
            available: Some(available_resources),
            labels: std::collections::HashMap::new(),
        }
    }
}
