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

//! Resolving peer nodes to dialable addresses and building the outbound gRPC transports.

use super::ServiceLocatorImpl;
use crate::node_address::{canonical_node_address_key, dialable_node_address};
use plexspaces_actor::ServiceLocator;
use std::sync::Arc;

impl ServiceLocatorImpl {
    pub(super) async fn resolve_application_service_target(
        &self,
        target: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error + Send + Sync>> {
        let ctx = self.request_context_for_system_operations().await;

        if target.starts_with("http://") || target.starts_with("https://") || target.contains(':') {
            let normalized = dialable_node_address(target);
            return Ok((normalized.clone(), normalized));
        }

        if let Some(object_registry) = self.get_object_registry().await {
            use plexspaces_proto::object_registry::v1::ObjectType;
            // A NODE row of a tenant is not a node: its address is never dialed.
            if let Ok(Some(registration)) = object_registry
                .lookup_full(&ctx, ObjectType::ObjectTypeNode, target)
                .await
                .map(|found| {
                    found.filter(plexspaces_actor::object_registrations::is_system_node_row)
                })
            {
                let normalized = dialable_node_address(&registration.grpc_address);
                return Ok((registration.object_id, normalized));
            }
        }

        let node_registry = self
            .get_node_registry()
            .await
            .ok_or_else(|| format!("Node not found: {} (no NodeRegistry)", target))?;

        if let Some(registration) = node_registry
            .lookup_node(&ctx, target)
            .await
            .map_err(|e| format!("NodeRegistry lookup failed: {}", e))?
        {
            let normalized = dialable_node_address(&registration.node_address);
            return Ok((registration.node_id, normalized));
        }

        let target_key = canonical_node_address_key(target);
        let (registrations, _) = node_registry
            .list_nodes(&ctx, None, 0, "")
            .await
            .map_err(|e| format!("NodeRegistry list failed: {}", e))?;
        if let Some(registration) = registrations.into_iter().find(|registration| {
            registration.node_id == target
                || canonical_node_address_key(&registration.node_address) == target_key
        }) {
            let normalized = dialable_node_address(&registration.node_address);
            return Ok((registration.node_id, normalized));
        }

        Err(format!("Node not found: {}", target).into())
    }

    /// Builds the plain gRPC actor and node transport clients over this locator's registries and
    /// connection manager.
    ///
    /// The node registers them (optionally wrapped by WebSocket clients) as the outbound
    /// transport; every service they need must already be initialized.
    pub async fn grpc_transport_clients(
        &self,
    ) -> Result<
        (
            Arc<plexspaces_actor::GrpcActorTransportClient>,
            Arc<plexspaces_actor::GrpcNodeTransportClient>,
        ),
        String,
    > {
        let object_registry = self
            .get_object_registry()
            .await
            .ok_or("ObjectRegistry is not initialized")?;
        let node_registry = self
            .get_node_registry()
            .await
            .ok_or("NodeRegistry is not initialized")?;
        let connections = self
            .get_grpc_connection_manager()
            .await
            .ok_or("GrpcConnectionManager is not initialized")?;
        Ok((
            Arc::new(plexspaces_actor::GrpcActorTransportClient::new(
                object_registry,
                node_registry,
                connections.clone(),
            )),
            Arc::new(plexspaces_actor::GrpcNodeTransportClient::new(connections)),
        ))
    }
}
