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

//! Node metrics and resource capacity.
//!
//! `NodeMetrics` is a proto type, so its construction and refresh live here as plain functions
//! and methods (no `Default` can be implemented for it). Capacity is the total/allocated/available
//! resource view that heartbeats publish for placement decisions.

use super::definition::Node;
use plexspaces_proto::node::v1::NodeMetrics;
use plexspaces_proto::{common::v1::ResourceSpec, node::v1::NodeCapacity};
use plexspaces_services::node_registry::list_registered_nodes;
use std::sync::Arc;

// Note: NodeMetrics is from proto crate, so we can't add methods to it
// Use direct field access: metrics.active_actors (u32) instead of usize

// Helper function to create default NodeMetrics (can't impl Default for external type)
pub(super) fn default_node_metrics(node_id: &str, cluster_name: &str) -> NodeMetrics {
    NodeMetrics {
        memory_used_bytes: 0,
        memory_available_bytes: 0,
        cpu_usage_percent: 0.0,
        uptime_seconds: 0,
        messages_routed: 0,
        local_deliveries: 0,
        remote_deliveries: 0,
        failed_deliveries: 0,
        active_actors: 0,
        connected_nodes: 0,
        shard_groups_created: 0,
        shard_messages_sent: 0,
        shard_messages_received: 0,
        shard_operations_total: 0,
        shard_operations_failed: 0,
        node_id: node_id.to_string(),
        cluster_name: cluster_name.to_string(),
    }
}

/// Total memory, CPU cores and disk of the host.
///
/// Runs the sysinfo calls in a blocking thread pool — System::new_all() + refresh_all()
/// + Disks::new_with_refreshed_list() are blocking syscalls that can take seconds
/// on macOS (process enumeration, I/O) and would starve the Tokio runtime.
async fn sample_host_resources() -> (u64, f64, u64) {
    tokio::task::spawn_blocking(|| {
        use sysinfo::{Disks, System};
        let mut sys = System::new_all();
        sys.refresh_all();
        let mem = sys.total_memory();
        let cpus = sys.cpus().len() as f64;
        let disks = Disks::new_with_refreshed_list();
        let disk: u64 = disks.iter().map(|d| d.total_space()).sum();
        (mem, cpus, disk)
    })
    .await
    .unwrap_or((0, 0.0, 0))
}

impl Node {
    /// Get node statistics
    ///
    /// ## Note
    /// For gRPC-based metrics, use `NodeService::get_metrics`.
    pub async fn metrics(&self) -> NodeMetrics {
        self.update_metrics_with_system_info().await;
        let mut m = self.metrics.read().await.clone();
        let sl: Arc<dyn plexspaces_actor::ServiceLocator> = self.service_locator.clone();
        if let Some(renderer) = sl.get_metrics_prometheus_renderer().await {
            let text = renderer.render_prometheus_text();
            plexspaces_actor::overlay_node_operational_counters_from_exposition(
                &text,
                self.id.as_str(),
                &mut m,
            );
        }
        m
    }

    /// Update metrics with current system info (CPU, memory, uptime, actors, connected nodes)
    pub async fn update_metrics_with_system_info(&self) {
        let process_snapshot = self
            .process_sampler
            .lock()
            .expect("process metrics sampler lock poisoned")
            .sample();

        // Calculate uptime (time since node started)
        let uptime_seconds = if let Some(start_time) = self.start_time.read().await.as_ref() {
            start_time.elapsed().as_secs()
        } else {
            0
        };

        // Get actor counts from ActorRegistry
        let active_actors =
            if let Some(actor_registry) = self.service_locator.actor_registry().await {
                actor_registry.live_actor_count().await as u32
            } else {
                0
            };
        let connected_nodes = self.count_connected_peers().await;

        // Update metrics
        let mut metrics = self.metrics.write().await;
        metrics.memory_used_bytes = process_snapshot.memory_used_bytes;
        metrics.memory_available_bytes = 0;
        metrics.cpu_usage_percent = process_snapshot.cpu_usage_percent;
        metrics.uptime_seconds = uptime_seconds;
        metrics.active_actors = active_actors;
        metrics.connected_nodes = connected_nodes;
    }

    /// Number of registered nodes other than this one.
    async fn count_connected_peers(&self) -> u32 {
        let service_locator_trait: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator().clone() as Arc<dyn plexspaces_actor::ServiceLocator>;
        if let Some(node_registry) = service_locator_trait.get_node_registry().await {
            let ctx = service_locator_trait
                .request_context_for_system_operations()
                .await;
            let local_node_id = self.id().as_str().to_string();
            // List nodes from registry (excluding self)
            match list_registered_nodes(node_registry.as_ref(), &ctx).await {
                Ok(nodes) => nodes.iter().filter(|n| n.node_id != local_node_id).count() as u32,
                Err(_) => 0,
            }
        } else {
            0
        }
    }

    /// Get node statistics (alias for metrics)
    ///
    /// ## Note
    /// For gRPC-based metrics, use `NodeService::get_metrics`.
    pub async fn stats(&self) -> NodeMetrics {
        self.metrics().await
    }

    /// Calculate the current node capacity.
    /// This includes total, allocated, and available resources.
    pub(crate) async fn calculate_node_capacity(&self) -> NodeCapacity {
        let (total_memory_bytes, total_cpu_cores, total_disk_bytes) = sample_host_resources().await;

        let total_resources = ResourceSpec {
            cpu_cores: total_cpu_cores,
            memory_bytes: total_memory_bytes,
            disk_bytes: total_disk_bytes,
            gpu_count: 0,            // Placeholder
            gpu_type: String::new(), // Placeholder
        };
        let allocated_resources = self.allocated_resources().await;

        // Available resources (use saturating_sub to prevent underflow when allocated > total)
        let available_resources = ResourceSpec {
            cpu_cores: (total_cpu_cores - allocated_resources.cpu_cores).max(0.0),
            memory_bytes: total_memory_bytes.saturating_sub(allocated_resources.memory_bytes),
            disk_bytes: total_disk_bytes.saturating_sub(allocated_resources.disk_bytes),
            gpu_count: 0u32.saturating_sub(allocated_resources.gpu_count), // Assuming 0 total GPUs for now, use saturating_sub to avoid overflow
            gpu_type: String::new(),
        };

        NodeCapacity {
            total: Some(total_resources),
            allocated: Some(allocated_resources),
            available: Some(available_resources),
            labels: self.config.metadata.clone(), // Using node metadata as labels for now
        }
    }

    /// Sum of the resource requirements of all active actors.
    async fn allocated_resources(&self) -> ResourceSpec {
        let mut allocated_cpu_cores = 0.0;
        let mut allocated_memory_bytes = 0u64;
        let mut allocated_disk_bytes = 0u64;
        let mut allocated_gpu_count = 0u32;

        // Get actor configs and sum up resource requirements
        let actor_configs = match self.actor_registry().await {
            Ok(registry) => registry.actor_config_entries().await,
            Err(_) => Vec::new(),
        };
        for (_tenant_id, _actor_id, config) in &actor_configs {
            if let Some(ref resource_reqs) = config.resource_requirements {
                let resources = resource_reqs
                    .placement
                    .as_ref()
                    .and_then(|p| p.resource_requirements.as_ref());
                if let Some(resources) = resources {
                    allocated_cpu_cores += resources.cpu_cores;
                    allocated_memory_bytes += resources.memory_bytes;
                    allocated_disk_bytes += resources.disk_bytes;
                    allocated_gpu_count += resources.gpu_count;
                }
            }
        }

        ResourceSpec {
            cpu_cores: allocated_cpu_cores,
            memory_bytes: allocated_memory_bytes,
            disk_bytes: allocated_disk_bytes,
            gpu_count: allocated_gpu_count,
            gpu_type: String::new(),
        }
    }
}
