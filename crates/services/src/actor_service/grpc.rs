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

//! The gRPC `ActorService` surface of [`ActorServiceImpl`]: a routing table over the handler
//! modules, plus the RPCs that are not implemented yet.

use async_trait::async_trait;
use std::pin::Pin;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

use plexspaces_proto::actor::v1::{
    actor_service_server::ActorService as ActorServiceTrait, ActorDownNotification,
    AllReduceShardGroupRequest, AllReduceShardGroupResponse, AskReplyRequest, AskReplyResponse,
    BarrierShardGroupRequest, BarrierShardGroupResponse, BroadcastShardGroupRequest,
    BroadcastShardGroupResponse, BulkUpdateShardGroupRequest, BulkUpdateShardGroupResponse,
    CheckActorExistsRequest, CheckActorExistsResponse, CreateShardGroupRequest,
    CreateShardGroupResponse, DeleteActorRequest, DeleteShardGroupRequest, DemonitorActorRequest,
    GetActorRequest, GetActorResponse, GetActorStatesRequest, GetActorStatesResponse,
    GetShardGroupRequest, GetShardGroupResponse, LinkActorRequest, LinkActorResponse,
    ListActorsRequest, ListActorsResponse, ListShardGroupsRequest, ListShardGroupsResponse,
    MapShardGroupRequest, MapShardGroupResponse, MonitorActorRequest, MonitorActorResponse,
    ReduceShardGroupRequest, ReduceShardGroupResponse, ScaleShardGroupRequest,
    ScaleShardGroupResponse, ScatterGatherRequest, ScatterGatherResponse, SendMessageRequest,
    SendMessageResponse, SendToShardRequest, SendToShardResponse, SpawnActorRequest,
    SpawnActorResponse, SpawnActorsRequest, SpawnActorsResponse, StreamMessageRequest,
    StreamMessageResponse, UnlinkActorRequest, UnlinkActorResponse,
};
use plexspaces_proto::common::v1::Empty;

use super::service::ActorServiceImpl;

/// Implement the ActorService gRPC trait
#[async_trait]
impl ActorServiceTrait for ActorServiceImpl {
    /// Send a message to an actor (fire-and-forget or request-reply)
    async fn send_message(
        &self,
        request: Request<SendMessageRequest>,
    ) -> Result<Response<SendMessageResponse>, Status> {
        self.send_message_rpc(request).await
    }

    // ========================================================================
    // Actor Lifecycle Management RPCs
    // ========================================================================

    async fn spawn_actor(
        &self,
        request: Request<SpawnActorRequest>,
    ) -> Result<Response<SpawnActorResponse>, Status> {
        self.spawn_actor_rpc(request).await
    }

    async fn get_actor(
        &self,
        _request: Request<GetActorRequest>,
    ) -> Result<Response<GetActorResponse>, Status> {
        Err(Status::unimplemented("get_actor not yet implemented"))
    }

    async fn list_actors(
        &self,
        _request: Request<ListActorsRequest>,
    ) -> Result<Response<ListActorsResponse>, Status> {
        Err(Status::unimplemented("list_actors not yet implemented"))
    }

    async fn delete_actor(
        &self,
        request: Request<DeleteActorRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.delete_actor_rpc(request).await
    }

    // ========================================================================
    // Actor State Management RPCs
    // ========================================================================

    // ========================================================================
    // Streaming & Monitoring RPCs
    // ========================================================================

    /// Stream type for bidirectional message streaming
    type StreamMessagesStream =
        Pin<Box<dyn Stream<Item = Result<StreamMessageResponse, Status>> + Send>>;

    async fn stream_messages(
        &self,
        _request: Request<tonic::Streaming<StreamMessageRequest>>,
    ) -> Result<Response<Self::StreamMessagesStream>, Status> {
        Err(Status::unimplemented("stream_messages not yet implemented"))
    }

    async fn monitor_actor(
        &self,
        request: Request<MonitorActorRequest>,
    ) -> Result<Response<MonitorActorResponse>, Status> {
        self.monitor_actor_rpc(request).await
    }

    async fn demonitor_actor(
        &self,
        request: Request<DemonitorActorRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.demonitor_actor_rpc(request).await
    }

    async fn notify_actor_down(
        &self,
        request: Request<ActorDownNotification>,
    ) -> Result<Response<Empty>, Status> {
        self.notify_actor_down_rpc(request).await
    }

    async fn link_actor(
        &self,
        request: Request<LinkActorRequest>,
    ) -> Result<Response<LinkActorResponse>, Status> {
        self.link_actor_rpc(request).await
    }

    async fn unlink_actor(
        &self,
        request: Request<UnlinkActorRequest>,
    ) -> Result<Response<UnlinkActorResponse>, Status> {
        self.unlink_actor_rpc(request).await
    }

    async fn peer_link_actor(
        &self,
        request: Request<LinkActorRequest>,
    ) -> Result<Response<LinkActorResponse>, Status> {
        self.peer_link_actor_rpc(request).await
    }

    async fn peer_unlink_actor(
        &self,
        request: Request<UnlinkActorRequest>,
    ) -> Result<Response<UnlinkActorResponse>, Status> {
        self.peer_unlink_actor_rpc(request).await
    }

    async fn get_actor_states(
        &self,
        request: Request<GetActorStatesRequest>,
    ) -> Result<Response<GetActorStatesResponse>, Status> {
        self.get_actor_states_rpc(request).await
    }

    async fn check_actor_exists(
        &self,
        _request: Request<CheckActorExistsRequest>,
    ) -> Result<Response<CheckActorExistsResponse>, Status> {
        Err(Status::unimplemented(
            "check_actor_exists not yet implemented",
        ))
    }

    async fn ask_reply(
        &self,
        request: Request<AskReplyRequest>,
    ) -> Result<Response<AskReplyResponse>, Status> {
        self.ask_reply_rpc(request).await
    }

    // ========================================================================
    // ShardGroup RPCs (data-parallel sharding)
    // ========================================================================

    async fn create_shard_group(
        &self,
        request: Request<CreateShardGroupRequest>,
    ) -> Result<Response<CreateShardGroupResponse>, Status> {
        self.create_shard_group_rpc(request).await
    }

    async fn spawn_actors(
        &self,
        request: Request<SpawnActorsRequest>,
    ) -> Result<Response<SpawnActorsResponse>, Status> {
        self.spawn_actors_rpc(request).await
    }

    async fn bulk_update_shard_group(
        &self,
        request: Request<BulkUpdateShardGroupRequest>,
    ) -> Result<Response<BulkUpdateShardGroupResponse>, Status> {
        self.bulk_update_shard_group_rpc(request).await
    }

    async fn map_shard_group(
        &self,
        request: Request<MapShardGroupRequest>,
    ) -> Result<Response<MapShardGroupResponse>, Status> {
        self.map_shard_group_rpc(request).await
    }

    async fn scatter_gather(
        &self,
        request: Request<ScatterGatherRequest>,
    ) -> Result<Response<ScatterGatherResponse>, Status> {
        self.scatter_gather_rpc(request).await
    }

    async fn broadcast_shard_group(
        &self,
        request: Request<BroadcastShardGroupRequest>,
    ) -> Result<Response<BroadcastShardGroupResponse>, Status> {
        self.broadcast_shard_group_rpc(request).await
    }

    async fn reduce_shard_group(
        &self,
        request: Request<ReduceShardGroupRequest>,
    ) -> Result<Response<ReduceShardGroupResponse>, Status> {
        self.reduce_shard_group_rpc(request).await
    }

    async fn all_reduce_shard_group(
        &self,
        request: Request<AllReduceShardGroupRequest>,
    ) -> Result<Response<AllReduceShardGroupResponse>, Status> {
        self.all_reduce_shard_group_rpc(request).await
    }

    async fn barrier_shard_group(
        &self,
        request: Request<BarrierShardGroupRequest>,
    ) -> Result<Response<BarrierShardGroupResponse>, Status> {
        self.barrier_shard_group_rpc(request).await
    }

    async fn delete_shard_group(
        &self,
        request: Request<DeleteShardGroupRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.delete_shard_group_rpc(request).await
    }

    async fn get_shard_group(
        &self,
        request: Request<GetShardGroupRequest>,
    ) -> Result<Response<GetShardGroupResponse>, Status> {
        self.get_shard_group_rpc(request).await
    }

    async fn scale_shard_group(
        &self,
        request: Request<ScaleShardGroupRequest>,
    ) -> Result<Response<ScaleShardGroupResponse>, Status> {
        self.scale_shard_group_rpc(request).await
    }

    async fn list_shard_groups(
        &self,
        request: Request<ListShardGroupsRequest>,
    ) -> Result<Response<ListShardGroupsResponse>, Status> {
        self.list_shard_groups_rpc(request).await
    }

    async fn send_to_shard(
        &self,
        request: Request<SendToShardRequest>,
    ) -> Result<Response<SendToShardResponse>, Status> {
        self.send_to_shard_rpc(request).await
    }
}
