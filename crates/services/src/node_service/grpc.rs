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

//! The gRPC `NodeService` surface: a routing table over the RPC modules.

use async_trait::async_trait;
use tonic::{Request, Response, Status};

use plexspaces_proto::node::v1::{
    node_service_server::NodeService as NodeServiceTrait, CalculateCapacityRequest,
    ConnectNodesRequest, ConnectNodesResponse, DisconnectNodesRequest, DisconnectNodesResponse,
    GetHealthRequest, GetHealthResponse, GetMetricsRequest, GetReleaseSpecRequest,
    GetReleaseSpecResponse, ListConnectedNodesRequest, ListConnectedNodesResponse,
    ListNodeApplicationsRequest, ListNodeApplicationsResponse, NodeCapacity, NodeMetrics,
    PingReqRequest, PingReqResponse, PingRequest, PingResponse, RegisterNodesRequest,
    RegisterNodesResponse, SendHeartbeatRequest, SendHeartbeatResponse,
    StreamConnectedNodesRequest, SyncMembershipRequest, SyncMembershipResponse,
    UnregisterNodeRequest, UnregisterNodeResponse,
};

use super::registry_rpc::ConnectedNodesStream;
use super::service::NodeServiceImpl;

#[async_trait]
impl NodeServiceTrait for NodeServiceImpl {
    async fn get_release_spec(
        &self,
        request: Request<GetReleaseSpecRequest>,
    ) -> Result<Response<GetReleaseSpecResponse>, Status> {
        self.get_release_spec_rpc(request).await
    }

    async fn register_nodes(
        &self,
        request: Request<RegisterNodesRequest>,
    ) -> Result<Response<RegisterNodesResponse>, Status> {
        self.register_nodes_rpc(request).await
    }

    async fn unregister_node(
        &self,
        request: Request<UnregisterNodeRequest>,
    ) -> Result<Response<UnregisterNodeResponse>, Status> {
        self.unregister_node_rpc(request).await
    }

    async fn list_connected_nodes(
        &self,
        request: Request<ListConnectedNodesRequest>,
    ) -> Result<Response<ListConnectedNodesResponse>, Status> {
        self.list_connected_nodes_rpc(request).await
    }

    type StreamConnectedNodesStream = ConnectedNodesStream;

    async fn stream_connected_nodes(
        &self,
        request: Request<StreamConnectedNodesRequest>,
    ) -> Result<Response<Self::StreamConnectedNodesStream>, Status> {
        self.stream_connected_nodes_rpc(request).await
    }

    async fn get_metrics(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<NodeMetrics>, Status> {
        self.get_metrics_rpc(request).await
    }

    async fn calculate_capacity(
        &self,
        request: Request<CalculateCapacityRequest>,
    ) -> Result<Response<NodeCapacity>, Status> {
        self.calculate_capacity_rpc(request).await
    }

    async fn list_node_applications(
        &self,
        request: Request<ListNodeApplicationsRequest>,
    ) -> Result<Response<ListNodeApplicationsResponse>, Status> {
        self.list_node_applications_rpc(request).await
    }

    async fn get_health(
        &self,
        request: Request<GetHealthRequest>,
    ) -> Result<Response<GetHealthResponse>, Status> {
        self.get_health_rpc(request).await
    }

    async fn send_heartbeat(
        &self,
        request: Request<SendHeartbeatRequest>,
    ) -> Result<Response<SendHeartbeatResponse>, Status> {
        self.send_heartbeat_rpc(request).await
    }

    // ============================================================================
    // SWIM Protocol RPCs
    // ============================================================================

    async fn ping(&self, request: Request<PingRequest>) -> Result<Response<PingResponse>, Status> {
        self.ping_rpc(request).await
    }

    async fn ping_req(
        &self,
        request: Request<PingReqRequest>,
    ) -> Result<Response<PingReqResponse>, Status> {
        self.ping_req_rpc(request).await
    }

    async fn sync_membership(
        &self,
        request: Request<SyncMembershipRequest>,
    ) -> Result<Response<SyncMembershipResponse>, Status> {
        self.sync_membership_rpc(request).await
    }

    // ============================================================================
    // Node Connectivity RPCs - Erlang-style Connect/Disconnect
    // ============================================================================

    async fn connect_nodes(
        &self,
        request: Request<ConnectNodesRequest>,
    ) -> Result<Response<ConnectNodesResponse>, Status> {
        self.connect_nodes_rpc(request).await
    }

    async fn disconnect_nodes(
        &self,
        request: Request<DisconnectNodesRequest>,
    ) -> Result<Response<DisconnectNodesResponse>, Status> {
        self.disconnect_nodes_rpc(request).await
    }
}
