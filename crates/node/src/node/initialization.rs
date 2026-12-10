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

//! Service-locator initialization of a node.
//!
//! Builds the effective `NodeConfig` (release defaults overridden by the identity and addresses
//! the node was built with) and populates the `ServiceLocator`. It is idempotent so that both
//! `NodeBuilder::build` and `Node::start` can call it.

use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::ServiceLocator as _;
use std::sync::Arc;

impl Node {
    /// Initialize services using create_default_service_locator
    ///
    /// ## Purpose
    /// Initializes all services in the ServiceLocator. This is called automatically by
    /// NodeBuilder::build() and Node::start(), so you typically don't need to call this manually.
    ///
    /// ## Idempotent
    /// Safe to call multiple times - uses a OnceCell-like pattern internally.
    pub async fn initialize_services(&self) -> Result<(), NodeError> {
        // CRITICAL: Node ID from NodeBuilder/CLI takes priority over release.yaml
        // This ensures --node-id "node1" overrides release.yaml's "my-node"
        let actual_node_id = self.id.as_str().to_string();
        let proto_node_config = self.effective_node_config(&actual_node_id).await;

        // The node id travels in `release.node` below, never through the process environment:
        // service initialization reads `config.node.id`, and a process-wide variable would be
        // overwritten by every other node started in the same process.
        // Initialize all services from the effective release configuration.
        // ServiceLocator now creates ActorFactoryImpl, facet factories, ActorServiceImpl, and TupleSpaceFactory.
        // Ensure release.node reflects the resolved node identity from NodeBuilder/CLI.
        self.service_locator
            .initialize_services(Some({
                let mut release = self.release_spec.read().await.clone().unwrap_or_default();
                release.node = Some(proto_node_config.clone());
                release
            }))
            .await;

        // The manager is built before the metrics service exists, so it is handed the service
        // as soon as initialization has created it: every registration after this admits its scope.
        if let Some(metrics) = self.service_locator.metrics_service().await {
            self.application_manager.set_metric_admission(metrics);
        }

        // Register ApplicationManager in ServiceLocator for ApplicationServiceImpl to use
        // (This is Node-specific, so it stays here)
        let app_manager: Arc<dyn plexspaces_actor::ApplicationManager> =
            self.application_manager.clone() as Arc<dyn plexspaces_actor::ApplicationManager>;
        self.service_locator
            .register_application_manager(app_manager)
            .await;

        self.register_default_channel_service().await;
        // Registered here so deploy_application works after build() (e.g. in tests); start()
        // finds it already registered.
        self.ensure_wasm_runtime().await?;

        // Update metrics with node_id and cluster_name from config
        {
            let mut metrics = self.metrics.write().await;
            metrics.node_id = proto_node_config.id.clone();
            metrics.cluster_name = proto_node_config.cluster_name.clone();
        }

        Ok(())
    }

    /// Determine NodeConfig: use release_spec.node for defaults, but override runtime-resolved
    /// identity and addresses from NodeBuilder/CLI so multi-node local runs do not keep the
    /// release.yaml default port in SWIM, seed-node self-alias checks, or gRPC dialing.
    async fn effective_node_config(
        &self,
        actual_node_id: &str,
    ) -> plexspaces_proto::node::v1::NodeConfig {
        let release_node = self
            .release_spec
            .read()
            .await
            .as_ref()
            .and_then(|spec| spec.node.clone());
        // Use NodeConfig from ReleaseSpec if available, otherwise derive it from the Node config
        let mut proto_node_config =
            release_node.unwrap_or_else(|| self.node_config_from_builder(actual_node_id));
        // CRITICAL: Override node ID with actual node ID from NodeBuilder/CLI
        // This ensures actor IDs use the correct node suffix for routing
        proto_node_config.id = actual_node_id.to_string();

        // CRITICAL: Ensure runtime-resolved identity and addresses win over release defaults.
        if !self.config.listen_addr.is_empty() {
            proto_node_config.listen_addr = self.config.listen_addr.clone();
        }
        if !self.config.grpc_address.is_empty() {
            proto_node_config.grpc_address = self.config.grpc_address.clone();
        } else {
            proto_node_config.grpc_address = self.config.listen_addr.clone();
        }
        // Propagate cluster_name from NodeBuilder config if explicitly set
        if !self.config.cluster_name.is_empty() {
            proto_node_config.cluster_name = self.config.cluster_name.clone();
        }
        proto_node_config
    }

    /// The NodeConfig the node was built with, for releases that carry no `node` section.
    fn node_config_from_builder(
        &self,
        actual_node_id: &str,
    ) -> plexspaces_proto::node::v1::NodeConfig {
        plexspaces_proto::node::v1::NodeConfig {
            id: actual_node_id.to_string(),
            listen_addr: self.config.listen_addr.clone(),
            cluster_seed_nodes: self.config.cluster_seed_nodes.clone(),
            cluster_name: self.config.cluster_name.clone(),
            max_connections: self.config.max_connections,
            heartbeat_interval_ms: self.config.heartbeat_interval_ms,
            clustering_enabled: self.config.clustering_enabled,
            grpc_connection_pool_size: self.config.grpc_connection_pool_size,
            metadata: self.config.metadata.clone(),
            node_registry: None,
            grpc_address: self.config.grpc_address.clone(),
            blob_http_port: self.config.blob_http_port,
            max_thin_sessions_per_tenant: self.config.max_thin_sessions_per_tenant,
            max_thin_sessions: self.config.max_thin_sessions,
            actor_quota: self.config.actor_quota.clone(),
            supervision_limits: self.config.supervision_limits.clone(),
            scheduling_limits: self.config.scheduling_limits.clone(),
        }
    }

    /// Actors and WASM host functions reach channels through the locator (tenant-scoped by
    /// each caller's RequestContext); shutdown() closes them via the same lookup.
    async fn register_default_channel_service(&self) {
        if self.service_locator.get_channel_service().await.is_none() {
            self.service_locator
                .register_channel_service(Arc::new(plexspaces_channel::ChannelServiceImpl::new()))
                .await;
        }
    }

    /// Returns the WASM runtime of the locator, creating and registering it on first use
    /// (the locator is idempotent for this).
    pub(super) async fn ensure_wasm_runtime(
        &self,
    ) -> Result<Arc<dyn plexspaces_actor::WasmRuntimeTrait>, NodeError> {
        if let Some(runtime) = self.service_locator.get_wasm_runtime().await {
            return Ok(runtime);
        }
        use plexspaces_wasm_runtime::WasmRuntime;
        let wasm_runtime = Arc::new(WasmRuntime::new().await.map_err(|e| {
            NodeError::ConfigError(format!("Failed to create WASM runtime: {}", e))
        })?);
        let wasm_runtime_trait: Arc<dyn plexspaces_actor::WasmRuntimeTrait> = wasm_runtime.clone();
        self.service_locator
            .register_wasm_runtime(wasm_runtime_trait.clone())
            .await;
        let mut stored_runtime = self.wasm_runtime.write().await;
        *stored_runtime = Some(wasm_runtime);
        Ok(wasm_runtime_trait)
    }
}
