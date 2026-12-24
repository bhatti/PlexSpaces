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

//! How a node becomes known to its cluster: registration in the `NodeRegistry`, address
//! lookup of peers, and the connection to the configured seed nodes.
//!
//! Registration and heartbeats share the same system context (cluster name as namespace), so
//! that context is derived once here.

use super::definition::Node;
use super::error::NodeError;
use super::types::NodeId;
use plexspaces_actor::{RequestContext, RequestContextExt as _, ServiceLocator as _};
use std::sync::Arc;

impl Node {
    /// Look up a remote node's address from NodeRegistry
    pub(super) async fn lookup_node_address(&self, node_id: &NodeId) -> Result<String, NodeError> {
        let service_locator_trait: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator().clone() as Arc<dyn plexspaces_actor::ServiceLocator>;
        if let Some(node_registry) = service_locator_trait.get_node_registry().await {
            let ctx = service_locator_trait
                .request_context_for_system_operations()
                .await;
            match node_registry.lookup_node(&ctx, node_id.as_str()).await {
                Ok(Some(registration)) => Ok(registration.node_address),
                Ok(None) => Err(NodeError::NodeNotConnected(node_id.clone())),
                Err(e) => Err(NodeError::NetworkError(format!(
                    "Failed to lookup node: {}",
                    e
                ))),
            }
        } else {
            Err(NodeError::NetworkError(
                "NodeRegistry not available".to_string(),
            ))
        }
    }

    /// Cluster name from the registered NodeConfig, `None` when it is not set.
    pub(super) async fn cluster_name(&self) -> Option<String> {
        self.service_locator
            .get_node_config()
            .await
            .and_then(|config| {
                if !config.cluster_name.is_empty() {
                    Some(config.cluster_name)
                } else {
                    None
                }
            })
    }

    /// System-operations context of the node: the cluster name is the namespace when defined.
    pub(super) async fn system_context(&self, cluster_name: Option<&str>) -> RequestContext {
        let service_locator_trait: Arc<dyn plexspaces_actor::ServiceLocator> =
            self.service_locator().clone() as Arc<dyn plexspaces_actor::ServiceLocator>;
        if let Some(cluster) = cluster_name {
            service_locator_trait
                .request_context_for_system_operations_with_namespace(cluster.to_string())
                .await
        } else {
            service_locator_trait
                .request_context_for_system_operations()
                .await
        }
    }

    /// Register the node in the NodeRegistry before heartbeats start, so it is immediately
    /// visible to placement and discovery.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when the node config or the registry is missing, or the
    /// registry rejects the registration.
    pub(super) async fn register_in_node_registry(&self) -> Result<(), NodeError> {
        // Registration needs the node config; fail before touching the registry without it.
        self.service_locator
            .get_node_config()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError("NodeConfig not found in ServiceLocator".to_string())
            })?;

        let node_id_str = self.id.as_str().to_string();
        let cluster_name = self.cluster_name().await;
        let registration_ctx = self.system_context(cluster_name.as_deref()).await;
        // A thin worker has no dialable address (it accepts no inbound connection): its row is a
        // thin node's, like the leader's row of its session.
        let thin_worker = self.gateway_config().await.is_some();
        let grpc_address = if thin_worker {
            plexspaces_common::thin_node_address(&node_id_str)
        } else {
            match self.service_locator.get_node_config().await {
                Some(config) => plexspaces_common::advertised_grpc_address(&config),
                None => plexspaces_common::dialable_node_address(&self.config.listen_addr),
            }
        };

        let Some(node_registry) = self.service_locator.get_node_registry().await else {
            return Err(NodeError::ConfigError(
                "NodeRegistry not found in ServiceLocator".to_string(),
            ));
        };
        let mut capabilities = self.config.metadata.clone();
        if let Some(cluster) = &cluster_name {
            capabilities.insert("cluster".to_string(), cluster.clone());
        }

        node_registry
            .register_node(
                &registration_ctx,
                plexspaces_proto::node::v1::NodeRegistration {
                    node_id: node_id_str.clone(),
                    node_address: grpc_address.clone(),
                    capabilities,
                    status: plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32,
                    node_role: if thin_worker {
                        plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32
                    } else {
                        plexspaces_proto::node::v1::NodeRole::NodeRoleUnspecified as i32
                    },
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| {
                NodeError::ConfigError(format!("Failed to register node in NodeRegistry: {}", e))
            })?;

        tracing::info!(
            node_id = %node_id_str,
            namespace = %registration_ctx.namespace(),
            cluster_name = ?cluster_name,
            grpc_address = %grpc_address,
            security_config = true,
            "Node registered in NodeRegistry"
        );
        Ok(())
    }

    /// Starts the SWIM probe loop of the node registry: peers are pinged for as long as the node
    /// runs, which keeps their registrations fresh (a probe answer refreshes the heartbeat the
    /// stale-registration scan reads) and finds a peer that restarts. Call once the node is
    /// listening; [`Self::stop_swim_probing`] ends it at shutdown.
    pub(super) async fn start_swim_probing(&self) {
        match self.service_locator.get_node_registry().await {
            Some(node_registry) => node_registry.start_gossip_protocol(),
            None => tracing::warn!("No NodeRegistry: peers will not be probed"),
        }
    }

    /// Stops the probe loop started by [`Self::start_swim_probing`].
    pub(super) async fn stop_swim_probing(&self) {
        if let Some(node_registry) = self.service_locator.get_node_registry().await {
            node_registry.stop_gossip_protocol().await;
        }
    }

    /// Connect to cluster_seed_nodes if configured (non-blocking; the node is already listening).
    pub(super) fn spawn_seed_node_connection(
        &self,
        node_connectivity: Arc<dyn plexspaces_actor::NodeConnectivity>,
    ) {
        let service_locator = self.service_locator.clone();
        tokio::spawn(async move {
            if let Some(cfg) = service_locator.get_node_config().await {
                if !cfg.cluster_seed_nodes.is_empty() {
                    let addrs = cfg.cluster_seed_nodes.clone();
                    match node_connectivity.connect_to_node_addresses(addrs).await {
                        Ok(r) => tracing::info!(
                            connected = r.connected.len(),
                            failed = r.failed.len(),
                            "Connected to cluster_seed_nodes"
                        ),
                        Err(e) => {
                            tracing::warn!(error = %e, "Failed to connect to cluster_seed_nodes")
                        }
                    }
                }
            }
        });
    }
}
