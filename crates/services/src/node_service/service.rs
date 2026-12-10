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

//! [`NodeServiceImpl`]: the type, its constructors and the helpers its RPC modules share.

use std::sync::Arc;
// The tokio clock is the real clock in production; tests pause and advance it.
use tokio::time::Instant;

use tokio::sync::RwLock;
use tonic::{Request, Status};

use plexspaces_actor::{
    NodeConnectivity, NodeRegistryTrait, ProcessResourceSampler, RequestContext, ServiceLocator,
};
use plexspaces_proto::node::v1::{NodeMetrics, ReleaseSpec};

use super::local_metrics::snapshot_local_node_metrics;
use crate::host_metrics::HostMetricsSampler;
use crate::request_context_from_grpc_call;

/// NodeService implementation.
///
/// Decision: the node injects its one start instant and samplers (docs/services.md "Node-wide
/// inputs"). Rejected: each constructor taking its own `Instant::now()` and samplers.
///
/// ## Thread Safety
/// NodeServiceImpl is `Send + Sync` and can be safely shared across gRPC handlers.
///
/// ## Performance
/// - Operational counters use the `metrics` crate (same pipeline as Prometheus export)
/// - System metrics are refreshed on each `get_metrics` call (sysinfo is efficient)
/// - Streams large result sets to minimize memory usage
pub struct NodeServiceImpl {
    /// ServiceLocator for accessing required services
    pub(super) service_locator: Arc<dyn ServiceLocator>,
    /// Local node ID
    pub(super) local_node_id: String,
    /// Local cluster name (from ReleaseSpec); used to only register nodes that match cluster.
    pub(super) local_cluster: String,
    /// Release spec (stored for get_release_spec)
    pub(super) release_spec: Arc<RwLock<Option<ReleaseSpec>>>,
    /// Registered NodeConnectivity (typically self; used for seed_nodes and cluster_seed_nodes)
    connectivity: Arc<RwLock<Option<Arc<dyn NodeConnectivity>>>>,
    /// The node's start instant, injected by the constructor (the base of the uptime)
    started_at: Instant,
    /// Reused process sampler so CPU metrics are based on consecutive observations.
    process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,
    /// Host sampler behind the available-memory figure of the node metrics.
    host_metrics: Arc<HostMetricsSampler>,
    /// The node's metrics service: the source of the operational counters of the node metrics.
    metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
}

impl NodeServiceImpl {
    /// Create a new NodeServiceImpl
    ///
    /// The node-wide start instant and samplers are injected so every service of the node
    /// reports the same uptime and reads the same samplers (see `docs/services.md`).
    ///
    /// ## Arguments
    /// * `service_locator` - ServiceLocator for accessing required services
    /// * `local_node_id` - ID of the local node
    /// * `started_at` - the node's start instant, the base of the uptime
    /// * `host_metrics` - the node-wide host sampler behind the available-memory figure
    /// * `process_sampler` - the node-wide process sampler behind CPU and memory
    /// * `metrics` - the node's metrics service, read for the operational counters
    pub fn new(
        service_locator: Arc<dyn ServiceLocator>,
        local_node_id: String,
        started_at: Instant,
        host_metrics: Arc<HostMetricsSampler>,
        process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,
        metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    ) -> Self {
        Self {
            service_locator,
            local_node_id,
            local_cluster: String::new(),
            release_spec: Arc::new(RwLock::new(None)),
            connectivity: Arc::new(RwLock::new(None)),
            started_at,
            process_sampler,
            host_metrics,
            metrics,
        }
    }

    /// Create a new NodeServiceImpl with ReleaseSpec
    ///
    /// ## Arguments
    /// * `service_locator` - ServiceLocator for accessing required services
    /// * `local_node_id` - ID of the local node
    /// * `release_spec` - ReleaseSpec for this node (local_cluster taken from spec.node.cluster_name)
    /// * `started_at`, `host_metrics`, `process_sampler`, `metrics` - as for [`Self::new`]
    pub fn with_release_spec(
        service_locator: Arc<dyn ServiceLocator>,
        local_node_id: String,
        release_spec: ReleaseSpec,
        started_at: Instant,
        host_metrics: Arc<HostMetricsSampler>,
        process_sampler: Arc<std::sync::Mutex<ProcessResourceSampler>>,
        metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    ) -> Self {
        let local_cluster = release_spec
            .node
            .as_ref()
            .map(|n| n.cluster_name.clone())
            .unwrap_or_default();
        Self {
            service_locator,
            local_node_id,
            local_cluster,
            release_spec: Arc::new(RwLock::new(Some(release_spec))),
            connectivity: Arc::new(RwLock::new(None)),
            started_at,
            process_sampler,
            host_metrics,
            metrics,
        }
    }

    /// Set or update the ReleaseSpec
    pub async fn set_release_spec(&self, spec: ReleaseSpec) {
        let mut guard = self.release_spec.write().await;
        *guard = Some(spec);
    }

    /// Get the release spec (for internal use: cluster check in connect_to_nodes_impl, and tests)
    pub async fn get_release_spec_internal(&self) -> Option<ReleaseSpec> {
        let guard = self.release_spec.read().await;
        guard.clone()
    }

    /// Returns the registered NodeConnectivity (typically self), for seed_nodes and cluster_seed_nodes.
    pub async fn get_node_connectivity(&self) -> Option<Arc<dyn NodeConnectivity>> {
        let guard = self.connectivity.read().await;
        guard.clone()
    }

    /// Registers the NodeConnectivity instance (node typically registers self after creation).
    pub async fn register_node_connectivity(&self, connectivity: Arc<dyn NodeConnectivity>) {
        let mut guard = self.connectivity.write().await;
        *guard = Some(connectivity);
    }

    /// Get node uptime in seconds
    pub fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    /// Extract RequestContext from gRPC request
    ///
    /// No namespace check (decision): no RPC here touches tenant data and `GetHealth` must stay
    /// open to restricted tokens. Rejected: authorizing the namespace as tenant-data services do.
    pub(super) async fn extract_context<T>(
        &self,
        request: &Request<T>,
    ) -> Result<RequestContext, Status> {
        let labels = std::collections::HashMap::new();
        // NodeService serves the membership calls peers make for themselves, which run in the
        // system scope when the auth layer vouched for them.
        request_context_from_grpc_call(
            request.metadata(),
            request.extensions(),
            &labels,
            &self.service_locator,
        )
        .await
        .map_err(|e| {
            plexspaces_actor::request_context_status(&e, plexspaces_actor::FallbackStatus::Unauthenticated, "Failed to extract context: ")
        })
    }

    /// The context of a membership change (register, unregister, heartbeat, disconnect).
    ///
    /// The auth layer's method policy admits these RPCs to the system scope only, and `NodeRegistry`
    /// requires that scope for a full node, so the change runs in it, as `ConnectNodes` does
    /// (docs/security.md, "Thin node registration").
    pub(super) async fn membership_context(&self) -> RequestContext {
        // system-scope: a membership change names a node, not a tenant's data.
        self.service_locator.request_context_for_system_operations().await
    }

    /// The node registry, or `INTERNAL` when none is registered.
    pub(super) async fn node_registry(&self) -> Result<Arc<dyn NodeRegistryTrait>, Status> {
        self.service_locator
            .get_node_registry()
            .await
            .ok_or_else(|| Status::internal("NodeRegistry not available"))
    }

    /// `NOT_FOUND` unless `node_id` is this node: node-local RPCs answer only for the local node.
    pub(super) fn ensure_local_node(&self, node_id: &str) -> Result<(), Status> {
        if node_id != self.local_node_id {
            return Err(Status::not_found(format!("Node not found: {}", node_id)));
        }
        Ok(())
    }

    /// Get node metrics with system info
    ///
    /// ## Performance
    /// - System metrics are refreshed on each call (sysinfo is efficient)
    /// - Actor/connection counts come from ServiceLocator
    /// - Message counters are read from Prometheus exposition (single source of truth)
    pub(super) async fn get_metrics_internal(&self) -> NodeMetrics {
        snapshot_local_node_metrics(
            self.service_locator.clone(),
            self.local_node_id.clone(),
            self.uptime_seconds(),
            super::host_memory_available_bytes(&self.host_metrics).await,
            self.process_sampler.clone(),
            self.metrics.as_ref(),
        )
        .await
    }

    /// Increment messages_routed counter (Prometheus pipeline; for tests and RPC hooks).
    pub fn increment_messages_routed(&self) {
        metrics::counter!("plexspaces_node_messages_routed_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(1);
    }

    /// Increment local_deliveries counter.
    pub fn increment_local_deliveries(&self) {
        metrics::counter!("plexspaces_node_local_deliveries_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(1);
    }

    /// Increment remote_deliveries counter.
    pub fn increment_remote_deliveries(&self) {
        metrics::counter!("plexspaces_node_remote_deliveries_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(1);
    }

    /// Increment failed_deliveries counter.
    pub fn increment_failed_deliveries(&self) {
        metrics::counter!("plexspaces_node_failed_deliveries_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(1);
    }
}
