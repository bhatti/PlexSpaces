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

//! gRPC-only implementations of `ActorTransportClient` and `NodeTransportClient`.
//!
//! # Purpose
//! These implementations delegate directly to the existing `GrpcConnectionManager`
//! pool. They are the default transport used when no WebSocket registry is registered.
//! When WS support is active, `WsActorTransportClient` / `WsNodeTransportClient`
//! (in `plexspaces-node`) wrap these as gRPC fallback.
//!
//! # Architecture
//! The actor client resolves a node id to a dialable address (ObjectRegistry first, then
//! NodeRegistry) and borrows the channel from the shared `GrpcConnectionManager`; the node
//! client is given the address by SWIM and only needs the connection manager.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::actor::v1::actor_service_client::ActorServiceClient;
use plexspaces_proto::actor::v1::{
    AskReplyRequest, AskReplyResponse, SendMessageRequest, SendMessageResponse,
};
use plexspaces_proto::node::v1::node_service_client::NodeServiceClient;
use plexspaces_proto::node::v1::{
    PingReqRequest, PingReqResponse, PingRequest, PingResponse, SyncMembershipRequest,
    SyncMembershipResponse,
};
use plexspaces_service_traits::{ActorTransportClient, NodeTransportClient};

use crate::actor_context::ObjectRegistry;
use crate::grpc_connection_manager::GrpcConnectionManager;
use crate::service_locator_trait::NodeRegistryTrait;
use plexspaces_common::{dialable_node_address, RequestContext, RequestContextExt};

/// A request a node makes for itself (membership, metrics): marked internal so the peer runs
/// it in the system scope, which it grants only to the node-internal methods.
pub fn internal_request<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    crate::NodeCallKind::Internal.apply(request.metadata_mut());
    request
}

/// A request a node makes on behalf of the caller of `ctx`: the peer runs it in the tenant and
/// namespace of `ctx` (delegated by this node), or in the system scope when `ctx` is the
/// system scope.
pub fn scoped_request<T>(ctx: &RequestContext, message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    crate::apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
    request
}

/// Pooled `ActorService` channel to `node_id`.
///
/// The address comes from the node's ObjectRegistry entry, falling back to the NodeRegistry
/// for nodes that only gossip membership. Both registries are optional so a locator that
/// provisions only one of them can share this resolution.
pub async fn actor_service_channel(
    object_registry: Option<&dyn ObjectRegistry>,
    node_registry: Option<&dyn NodeRegistryTrait>,
    connections: &GrpcConnectionManager,
    node_id: &str,
) -> Result<crate::NodeChannel, Box<dyn std::error::Error + Send + Sync>> {
    use plexspaces_proto::object_registry::v1::ObjectType;

    // system-scope: resolving a node's address is node discovery, no tenant data.
    let ctx = RequestContext::system_admin();
    let registered = match object_registry {
        Some(registry) => registry
            .lookup_full(&ctx, ObjectType::ObjectTypeNode, node_id)
            .await
            .ok()
            .flatten()
            // A NODE row of a tenant is not a node: its address is never dialed.
            .filter(crate::object_registrations::is_system_node_row),
        None => None,
    };
    let node_address = match registered {
        Some(registration) => dialable_node_address(&registration.grpc_address),
        None => {
            let node_registry = node_registry.ok_or_else(|| {
                format!("Node not found: {node_id} (no ObjectRegistry or NodeRegistry)")
            })?;
            let registration = node_registry
                .lookup_node(&ctx, node_id)
                .await
                .map_err(|e| format!("NodeRegistry lookup failed: {}", e))?
                .ok_or_else(|| format!("Node not found: {}", node_id))?;
            dialable_node_address(registration.node_address.trim())
        }
    };

    connections
        .get_actor_service_connection(node_id, &node_address)
        .await
        .map_err(|e| format!("Connection failed: {}", e).into())
}

// ─────────────────────────────────────────────────────────────────────────────
// GrpcActorTransportClient
// ─────────────────────────────────────────────────────────────────────────────

/// gRPC implementation of `ActorTransportClient`.
///
/// # Purpose
/// Used when there is no active WebSocket session for the target node.
/// Routes actor calls through the pooled gRPC channels managed by
/// `GrpcConnectionManager`.
///
/// # Lifecycle
/// Constructed at node startup and registered via
/// `InitializableServiceLocator::register_actor_transport_client()`.
pub struct GrpcActorTransportClient {
    object_registry: Arc<dyn ObjectRegistry>,
    node_registry: Arc<dyn NodeRegistryTrait>,
    connections: Arc<GrpcConnectionManager>,
}

impl GrpcActorTransportClient {
    /// Create a client that resolves nodes through the two registries and dials through
    /// `connections`.
    pub fn new(
        object_registry: Arc<dyn ObjectRegistry>,
        node_registry: Arc<dyn NodeRegistryTrait>,
        connections: Arc<GrpcConnectionManager>,
    ) -> Self {
        Self {
            object_registry,
            node_registry,
            connections,
        }
    }
}

#[async_trait]
impl ActorTransportClient for GrpcActorTransportClient {
    async fn send_message(
        &self,
        node_id: &str,
        request: tonic::Request<SendMessageRequest>,
    ) -> Result<tonic::Response<SendMessageResponse>, tonic::Status> {
        let channel = actor_service_channel(
            Some(self.object_registry.as_ref()),
            Some(self.node_registry.as_ref()),
            &self.connections,
            node_id,
        )
        .await
            .map_err(|e| {
                tonic::Status::unavailable(format!("Cannot connect to node '{}': {}", node_id, e))
            })?;
        crate::grpc_client!(ActorServiceClient, channel).send_message(request).await
    }

    async fn ask_reply(
        &self,
        node_id: &str,
        request: tonic::Request<AskReplyRequest>,
    ) -> Result<tonic::Response<AskReplyResponse>, tonic::Status> {
        let channel = actor_service_channel(
            Some(self.object_registry.as_ref()),
            Some(self.node_registry.as_ref()),
            &self.connections,
            node_id,
        )
        .await
            .map_err(|e| {
                tonic::Status::unavailable(format!("Cannot connect to node '{}': {}", node_id, e))
            })?;
        crate::grpc_client!(ActorServiceClient, channel).ask_reply(request).await
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// GrpcNodeTransportClient
// ─────────────────────────────────────────────────────────────────────────────

/// gRPC implementation of `NodeTransportClient`.
///
/// # Purpose
/// Used by the SWIM protocol (`NodeRegistry::direct_ping`, `indirect_ping`) and
/// `NodeService::notify_disconnect` when no WS session exists for the target node.
pub struct GrpcNodeTransportClient {
    connections: Arc<GrpcConnectionManager>,
}

impl GrpcNodeTransportClient {
    /// Create a client that dials through `connections`.
    pub fn new(connections: Arc<GrpcConnectionManager>) -> Self {
        Self { connections }
    }

    async fn node_channel(
        &self,
        node_id: &str,
        address: &str,
    ) -> Result<crate::NodeChannel, Box<dyn std::error::Error + Send + Sync>> {
        use crate::grpc_connection_manager::ServiceType;
        self.connections
            .get_connection(ServiceType::ServiceNameNodeService, node_id, address)
            .await
            .map_err(|e| format!("Failed to get channel for node '{}': {}", node_id, e).into())
    }
}

#[async_trait]
impl NodeTransportClient for GrpcNodeTransportClient {
    async fn ping(
        &self,
        node_id: &str,
        address: &str,
        request: PingRequest,
        timeout: Duration,
    ) -> Result<PingResponse, Box<dyn std::error::Error + Send + Sync>> {
        let channel = self.node_channel(node_id, address).await?;
        let mut client = crate::grpc_client!(NodeServiceClient, channel);
        let response = tokio::time::timeout(timeout, client.ping(internal_request(request)))
            .await
            .map_err(|_| "Ping timeout")?
            .map_err(|e| format!("Ping to '{}' failed: {}", node_id, e))?;
        Ok(response.into_inner())
    }

    async fn ping_req(
        &self,
        node_id: &str,
        address: &str,
        request: PingReqRequest,
        timeout: Duration,
    ) -> Result<PingReqResponse, Box<dyn std::error::Error + Send + Sync>> {
        let channel = self.node_channel(node_id, address).await?;
        let mut client = crate::grpc_client!(NodeServiceClient, channel);
        let response = tokio::time::timeout(timeout, client.ping_req(internal_request(request)))
            .await
            .map_err(|_| "PingReq timeout")?
            // Keeps the gRPC code (as a `tonic::Status`) so the failure detector can tell an
            // intermediary that cannot probe (`Unimplemented`) from one that failed.
            .map_err(|e| {
                tonic::Status::new(e.code(), format!("PingReq to '{}' failed: {}", node_id, e.message()))
            })?;
        Ok(response.into_inner())
    }

    async fn sync_membership(
        &self,
        node_id: &str,
        address: &str,
        request: SyncMembershipRequest,
        timeout: Duration,
    ) -> Result<SyncMembershipResponse, Box<dyn std::error::Error + Send + Sync>> {
        let channel = self.node_channel(node_id, address).await?;
        let mut client = crate::grpc_client!(NodeServiceClient, channel);
        let response = tokio::time::timeout(
            timeout,
            client.sync_membership(internal_request(request)),
        )
        .await
        .map_err(|_| "SyncMembership timeout")?
        .map_err(|e| format!("SyncMembership to '{}' failed: {}", node_id, e))?;
        Ok(response.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    // Verify the types are Send + Sync (compile-time check — no runtime assertion)
    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn grpc_actor_transport_client_is_send_sync() {
        // Would fail to compile if GrpcActorTransportClient is not Send+Sync
        assert_send_sync::<GrpcActorTransportClient>();
    }

    #[test]
    fn grpc_node_transport_client_is_send_sync() {
        assert_send_sync::<GrpcNodeTransportClient>();
    }

    #[test]
    fn trait_objects_are_arc_compatible() {
        // Verify dyn upcasting compiles — these are API surface tests
        fn accepts_actor(_: Arc<dyn ActorTransportClient>) {}
        fn accepts_node(_: Arc<dyn NodeTransportClient>) {}

        // These function signatures compile only if the bounds are correct
        let _ = accepts_actor;
        let _ = accepts_node;
    }
}
