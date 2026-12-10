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

//! Node membership RPCs backed by the node registry: release spec, register/unregister, listing
//! and streaming of connected nodes, and heartbeats.

use std::pin::Pin;
use std::time::SystemTime;

use futures::Stream;
use prost_types::Timestamp;
use tonic::{Request, Response, Status};
use tracing::info;

use plexspaces_actor::mask_release_spec;
use plexspaces_proto::node::v1::{
    GetReleaseSpecRequest, GetReleaseSpecResponse, ListConnectedNodesRequest,
    ListConnectedNodesResponse, NodeRegistration, RegisterNodesRequest, RegisterNodesResponse,
    SendHeartbeatRequest, SendHeartbeatResponse, StreamConnectedNodesRequest,
    UnregisterNodeRequest, UnregisterNodeResponse,
};

use super::service::NodeServiceImpl;

/// The stream of registrations returned by `StreamConnectedNodes`.
pub(super) type ConnectedNodesStream =
    Pin<Box<dyn Stream<Item = Result<NodeRegistration, Status>> + Send + 'static>>;

impl NodeServiceImpl {
    pub(super) async fn get_release_spec_rpc(
        &self,
        request: Request<GetReleaseSpecRequest>,
    ) -> Result<Response<GetReleaseSpecResponse>, Status> {
        let _ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        // Only return release spec for local node
        self.ensure_local_node(&req.node_id)?;

        // Get release spec and mask secrets before returning
        let spec_guard = self.release_spec.read().await;
        let masked_spec = spec_guard.as_ref().map(|spec| {
            // SECURITY: Mask all secrets before returning via API
            // This prevents credential leakage in logs, responses, etc.
            mask_release_spec(spec.clone())
        });

        info!(
            node_id = %req.node_id,
            has_spec = %masked_spec.is_some(),
            "GetReleaseSpec request"
        );

        Ok(Response::new(GetReleaseSpecResponse {
            request_id: req.request_id.clone(),
            release_spec: masked_spec,
        }))
    }

    pub(super) async fn register_nodes_rpc(
        &self,
        request: Request<RegisterNodesRequest>,
    ) -> Result<Response<RegisterNodesResponse>, Status> {
        let _caller = self.extract_context(&request).await?;
        let ctx = self.membership_context().await;
        let req = request.into_inner();
        let request_id = req.request_id.clone();

        let node_registry = self.node_registry().await?;

        let mut registered_ids = Vec::new();
        let mut errors = std::collections::HashMap::new();

        for node_reg in req.nodes {
            let node_id = node_reg.node_id.clone();
            match node_registry.register_node(&ctx, node_reg).await {
                Ok(()) => {
                    registered_ids.push(node_id);
                }
                Err(e) => {
                    errors.insert(node_id, e.to_string());
                }
            }
        }

        info!(
            "Registered {} nodes, {} errors",
            registered_ids.len(),
            errors.len()
        );

        Ok(Response::new(RegisterNodesResponse {
            request_id,
            registered_node_ids: registered_ids,
            errors,
        }))
    }

    pub(super) async fn unregister_node_rpc(
        &self,
        request: Request<UnregisterNodeRequest>,
    ) -> Result<Response<UnregisterNodeResponse>, Status> {
        let _caller = self.extract_context(&request).await?;
        let ctx = self.membership_context().await;
        let req = request.into_inner();

        let node_registry = self.node_registry().await?;

        node_registry
            .unregister_node(&ctx, &req.node_id)
            .await
            .map_err(|e| crate::internal_failure::internal_failure("unregister node", &e))?;

        info!("Unregistered node: {}", req.node_id);

        Ok(Response::new(UnregisterNodeResponse {
            request_id: req.request_id.clone(),
            success: true,
        }))
    }

    pub(super) async fn list_connected_nodes_rpc(
        &self,
        request: Request<ListConnectedNodesRequest>,
    ) -> Result<Response<ListConnectedNodesResponse>, Status> {
        let ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        let node_registry = self.node_registry().await?;

        let cluster = if req.cluster.is_empty() {
            None
        } else {
            Some(req.cluster.as_str())
        };
        let page_size = plexspaces_common::clamp_page_size(req.page_size)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;

        let (nodes, next_token) = node_registry
            .list_nodes(&ctx, cluster, page_size as u32, &req.page_token)
            .await
            .map_err(|e| crate::internal_failure::internal_failure("list nodes", &e))?;

        let total_count = nodes.len() as i32;
        Ok(Response::new(ListConnectedNodesResponse {
            request_id: req.request_id.clone(),
            nodes,
            next_page_token: next_token,
            total_count,
        }))
    }

    pub(super) async fn stream_connected_nodes_rpc(
        &self,
        request: Request<StreamConnectedNodesRequest>,
    ) -> Result<Response<ConnectedNodesStream>, Status> {
        let ctx = self.extract_context(&request).await?;
        let req = request.into_inner();

        let node_registry = self.node_registry().await?;

        let cluster = if req.cluster.is_empty() {
            None
        } else {
            Some(req.cluster.clone())
        };

        // Stream nodes from registry
        let ctx_clone = ctx.clone();
        let cluster_clone = cluster.clone();

        let stream = async_stream::try_stream! {
            let mut page_token = String::new();
            loop {
                let cluster_ref = cluster_clone.as_deref();
                let (nodes, next_token) = node_registry.list_nodes(&ctx_clone, cluster_ref, plexspaces_common::DEFAULT_PAGE_SIZE as u32, &page_token).await
                    .map_err(|e| crate::internal_failure::internal_failure("list nodes", &e))?;

                for node in nodes {
                    yield node;
                }

                if next_token.is_empty() {
                    break;
                }
                page_token = next_token;
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }

    pub(super) async fn send_heartbeat_rpc(
        &self,
        request: Request<SendHeartbeatRequest>,
    ) -> Result<Response<SendHeartbeatResponse>, Status> {
        let _caller = self.extract_context(&request).await?;
        let ctx = self.membership_context().await;
        let req = request.into_inner();
        let request_id = req.request_id.clone();

        let node_registry = self.node_registry().await?;

        node_registry
            .send_heartbeat(&ctx, &req.node_id, req.capacity)
            .await
            .map_err(|e| crate::internal_failure::internal_failure("send heartbeat", &e))?;

        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();

        Ok(Response::new(SendHeartbeatResponse {
            request_id,
            acknowledged: true,
            server_time: Some(Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }),
        }))
    }
}
