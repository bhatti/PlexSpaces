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


//! The node's outbound clients: gRPC channels to peer nodes, the transport-agnostic actor and
//! node clients, and the resilient HTTP client for service links.
//!
//! # Purpose
//! Keeps everything a component needs to *call out* in one place, built from the registries and
//! the [`GrpcConnectionManager`] it is constructed with, instead of spreading those lookups over
//! the `ServiceLocator`. Mirrors how [`GrpcConnectionManager`] is exposed.
//!
//! # Architecture Context
//! Built once during node service initialization (after the object registry, node registry and
//! connection manager exist) and read through `ServiceLocator::get_clients_manager`. The node
//! registers the transport clients after its listeners are up, and the service-link service
//! replaces the HTTP client when the links change, so those three are interior-mutable slots.
//!
//! # Examples
//! ```rust,ignore
//! let clients = locator.get_clients_manager().await.ok_or("clients not initialized")?;
//! let channel = clients.actor_service_client("node-2").await?;
//! ```

use std::sync::Arc;

use plexspaces_common::{dialable_node_address, is_thin_node_id};
use plexspaces_service_traits::{ActorTransportClient, NodeTransportClient};
use tokio::sync::RwLock;

use crate::grpc_transport_client::{
    actor_service_channel, GrpcActorTransportClient, GrpcNodeTransportClient,
};
use crate::{
    GrpcConnectionManager, NodeChannel, NodeRegistryTrait, ObjectRegistry, OutboundHttpClient,
    RequestContext,
};

type ClientError = Box<dyn std::error::Error + Send + Sync>;

/// Outbound clients of one node. See the module docs.
pub struct ClientsManager {
    object_registry: Arc<dyn ObjectRegistry>,
    node_registry: Arc<dyn NodeRegistryTrait>,
    connections: Arc<GrpcConnectionManager>,
    actor_transport_client: RwLock<Option<Arc<dyn ActorTransportClient>>>,
    node_transport_client: RwLock<Option<Arc<dyn NodeTransportClient>>>,
    outbound_http_client: RwLock<Option<Arc<dyn OutboundHttpClient>>>,
}

impl ClientsManager {
    /// Creates a manager that resolves peers through `object_registry` and `node_registry` and
    /// dials them over `connections`. No transport or HTTP client is registered yet.
    pub fn new(
        object_registry: Arc<dyn ObjectRegistry>,
        node_registry: Arc<dyn NodeRegistryTrait>,
        connections: Arc<GrpcConnectionManager>,
    ) -> Self {
        Self {
            object_registry,
            node_registry,
            connections,
            actor_transport_client: RwLock::new(None),
            node_transport_client: RwLock::new(None),
            outbound_http_client: RwLock::new(None),
        }
    }

    /// A pooled `ActorService` channel to `node_id`.
    pub async fn actor_service_client(&self, node_id: &str) -> Result<NodeChannel, ClientError> {
        actor_service_channel(
            Some(self.object_registry.as_ref()),
            Some(self.node_registry.as_ref()),
            &self.connections,
            node_id,
        )
        .await
    }

    /// A pooled `ApplicationService` channel to `node_id`.
    ///
    /// A tenant `ctx` reaches only a registered full node; the system scope may also dial an
    /// address (see [`Self::resolve_application_service_target`]).
    pub async fn application_service_client(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<NodeChannel, ClientError> {
        let (connection_key, node_address) =
            self.resolve_application_service_target(ctx, node_id).await?;
        self.connections
            .get_application_service_connection(&connection_key, &node_address)
            .await
            .map_err(|e| format!("Connection failed: {}", e).into())
    }

    /// Resolves `target` to a `(connection key, dialable address)` pair for `caller`.
    ///
    /// Decision: a tenant caller reaches only a registered full node, found by `lookup_node`
    /// (cache and SWIM) by id or registered address; anything else is refused before any dial
    /// and no cluster listing runs for it. Rejected: listing the cluster for every miss (a read
    /// per probe), an allow-list config (a second source of truth). docs/detailed-design.md,
    /// pagination rules (`NodeRegistry::list_nodes`).
    pub async fn resolve_application_service_target(
        &self,
        caller: &RequestContext,
        target: &str,
    ) -> Result<(String, String), ClientError> {
        use crate::RequestContextExt;

        if !caller.is_system_admin() {
            return self.resolve_registered_full_node(caller, target).await;
        }
        // A thin id contains `:` and would read as a direct address below; a thin node is reached
        // over its WebSocket session, never dialed.
        if is_thin_node_id(target) {
            return Err(format!("Node not found: {}", target).into());
        }
        // system-scope: resolving a node's address is node discovery, no tenant data.
        let ctx = RequestContext::system_admin();

        if target.starts_with("http://") || target.starts_with("https://") || target.contains(':') {
            let normalized = dialable_node_address(target);
            return Ok((normalized.clone(), normalized));
        }

        use plexspaces_proto::object_registry::v1::ObjectType;
        // A NODE row of a tenant is not a node: its address is never dialed.
        if let Ok(Some(registration)) = self
            .object_registry
            .lookup_full(&ctx, ObjectType::ObjectTypeNode, target)
            .await
            .map(|found| found.filter(crate::object_registrations::is_system_node_row))
        {
            let normalized = dialable_node_address(&registration.grpc_address);
            return Ok((registration.object_id, normalized));
        }

        if let Some(registration) = self
            .node_registry
            .lookup_node(&ctx, target)
            .await
            .map_err(|e| format!("NodeRegistry lookup failed: {}", e))?
        {
            let normalized = dialable_node_address(&registration.node_address);
            return Ok((registration.node_id, normalized));
        }

        // Decision: the full listing runs only for an address, the one thing the lookup above
        // cannot match; a miss on a plain name must not cost a cluster-wide read (docs/security.md).
        if crate::looks_like_node_address(target) {
            let registrations =
                crate::list_all_nodes(self.node_registry.as_ref(), &ctx, None)
                    .await
                    .map_err(|e| format!("NodeRegistry list failed: {}", e))?;
            if let Some(registration) = crate::matching_node_registration(target, &registrations) {
                let normalized = dialable_node_address(&registration.node_address);
                return Ok((registration.node_id.clone(), normalized));
            }
        }

        Err(format!("Node not found: {}", target).into())
    }

    /// The tenant path of [`Self::resolve_application_service_target`]: a registered full node
    /// or a not-found error; a thin id is never dialed, even the caller's own.
    async fn resolve_registered_full_node(
        &self,
        caller: &RequestContext,
        target: &str,
    ) -> Result<(String, String), ClientError> {
        match self
            .node_registry
            .lookup_node(caller, target)
            .await
            .map_err(|e| format!("NodeRegistry lookup failed: {}", e))?
        {
            Some(registration) if !is_thin_node_id(&registration.node_id) => {
                let normalized = dialable_node_address(&registration.node_address);
                Ok((registration.node_id, normalized))
            }
            _ => Err(format!("Node not found: {}", target).into()),
        }
    }

    /// Builds the plain gRPC actor and node transport clients over this manager's registries
    /// and connection manager. The node registers them (optionally wrapped by WebSocket
    /// clients) as the outbound transport.
    pub fn grpc_transport_clients(
        &self,
    ) -> (Arc<GrpcActorTransportClient>, Arc<GrpcNodeTransportClient>) {
        (
            Arc::new(GrpcActorTransportClient::new(
                self.object_registry.clone(),
                self.node_registry.clone(),
                self.connections.clone(),
            )),
            Arc::new(GrpcNodeTransportClient::new(self.connections.clone())),
        )
    }

    /// The transport-agnostic actor client, once registered.
    pub async fn actor_transport_client(&self) -> Option<Arc<dyn ActorTransportClient>> {
        self.actor_transport_client.read().await.clone()
    }

    /// Registers the transport-agnostic actor client.
    pub async fn register_actor_transport_client(&self, client: Arc<dyn ActorTransportClient>) {
        *self.actor_transport_client.write().await = Some(client);
    }

    /// The transport-agnostic node client, once registered.
    pub async fn node_transport_client(&self) -> Option<Arc<dyn NodeTransportClient>> {
        self.node_transport_client.read().await.clone()
    }

    /// Registers the transport-agnostic node client.
    pub async fn register_node_transport_client(&self, client: Arc<dyn NodeTransportClient>) {
        *self.node_transport_client.write().await = Some(client);
    }

    /// The outbound HTTP client for `RuntimeConfig.service_links`, if any link is configured.
    pub async fn outbound_http_client(&self) -> Option<Arc<dyn OutboundHttpClient>> {
        self.outbound_http_client.read().await.clone()
    }

    /// Registers the outbound HTTP client, replacing the current one.
    pub async fn register_outbound_http_client(&self, client: Arc<dyn OutboundHttpClient>) {
        *self.outbound_http_client.write().await = Some(client);
    }

    /// Removes the outbound HTTP client (all service links were removed).
    pub async fn unregister_outbound_http_client(&self) {
        *self.outbound_http_client.write().await = None;
    }
}
