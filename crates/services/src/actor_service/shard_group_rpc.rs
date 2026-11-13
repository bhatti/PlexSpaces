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

//! ShardGroup RPCs (data-parallel sharding). Each handler resolves the caller's context and
//! delegates to the `*_internal` operation in `partition`; this file owns the gRPC mapping.

use tonic::{Request, Response, Status};

use plexspaces_actor::parallel::shard_group_config;
use plexspaces_actor::monitoring::record_node_shard_messages_sent;
use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, AllReduceShardGroupResponse, BarrierShardGroupRequest,
    BarrierShardGroupResponse, BroadcastShardGroupRequest, BroadcastShardGroupResponse,
    BulkUpdateShardGroupRequest, BulkUpdateShardGroupResponse, CreateShardGroupRequest,
    CreateShardGroupResponse, DeleteShardGroupRequest, GetShardGroupRequest,
    GetShardGroupResponse, ListShardGroupsRequest, ListShardGroupsResponse, MapShardGroupRequest,
    MapShardGroupResponse, ReduceShardGroupRequest, ReduceShardGroupResponse,
    ScaleShardGroupRequest, ScaleShardGroupResponse, ScatterGatherRequest, ScatterGatherResponse,
    SendToShardRequest, SendToShardResponse, ShardGroup, ShardGroupState, SpawnActorsRequest,
    SpawnActorsResponse,
};
use plexspaces_proto::common::v1::Empty;

use super::partition;
use super::service::ActorServiceImpl;

/// Maps a ShardGroup operation error to a gRPC status: a `Status` raised by the operation
/// (NOT_FOUND, FAILED_PRECONDITION, ...) is passed through; anything else is INTERNAL.
fn shard_group_status(operation: &str, error: Box<dyn std::error::Error + Send + Sync>) -> Status {
    match error.downcast::<Status>() {
        Ok(status) => *status,
        Err(error) => Status::internal(format!("Failed to {operation}: {error}")),
    }
}

impl ActorServiceImpl {
    pub(super) async fn create_shard_group_rpc(
        &self,
        request: Request<CreateShardGroupRequest>,
    ) -> Result<Response<CreateShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;

        let req = request.into_inner();
        let resp = self
            .create_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("create ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn spawn_actors_rpc(
        &self,
        request: Request<SpawnActorsRequest>,
    ) -> Result<Response<SpawnActorsResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        let resp = plexspaces_actor::actor_context::ActorService::spawn_actors(self, &ctx, req)
            .await
            .map_err(|e| shard_group_status("spawn actors", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn bulk_update_shard_group_rpc(
        &self,
        request: Request<BulkUpdateShardGroupRequest>,
    ) -> Result<Response<BulkUpdateShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.updates.values())?;
        let resp = self
            .bulk_update_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("bulk update ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn map_shard_group_rpc(
        &self,
        request: Request<MapShardGroupRequest>,
    ) -> Result<Response<MapShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.map_function.iter())?;
        let group_id = req.group_id.clone();
        let resp = self
            .map_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| {
                let status = shard_group_status("map ShardGroup", e);
                tracing::error!(group_id = %group_id, error = %status, "Failed to map ShardGroup");
                status
            })?;
        Ok(Response::new(resp))
    }

    pub(super) async fn scatter_gather_rpc(
        &self,
        request: Request<ScatterGatherRequest>,
    ) -> Result<Response<ScatterGatherResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.query.iter())?;
        let resp = self
            .scatter_gather_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("scatter-gather ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn broadcast_shard_group_rpc(
        &self,
        request: Request<BroadcastShardGroupRequest>,
    ) -> Result<Response<BroadcastShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.message.iter())?;
        let resp = self
            .broadcast_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("broadcast ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn reduce_shard_group_rpc(
        &self,
        request: Request<ReduceShardGroupRequest>,
    ) -> Result<Response<ReduceShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.map_function.iter())?;
        let resp = self
            .reduce_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("reduce ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn all_reduce_shard_group_rpc(
        &self,
        request: Request<AllReduceShardGroupRequest>,
    ) -> Result<Response<AllReduceShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.map_function.iter())?;
        let resp = self
            .all_reduce_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("all-reduce ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn barrier_shard_group_rpc(
        &self,
        request: Request<BarrierShardGroupRequest>,
    ) -> Result<Response<BarrierShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        let resp = self
            .barrier_shard_group_internal(&ctx, req)
            .await
            .map_err(|e| shard_group_status("barrier ShardGroup", e))?;
        Ok(Response::new(resp))
    }

    pub(super) async fn delete_shard_group_rpc(
        &self,
        request: Request<DeleteShardGroupRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;

        let req = request.into_inner();

        // Get group
        let group_key = partition::ShardGroupKey::new(&ctx, &req.group_id);
        let group = {
            let groups = self.shard_groups.read().await;
            groups.get(&group_key).cloned()
        };

        let group = match group {
            Some(g) => g,
            None => {
                // Idempotent: succeed if group doesn't exist
                return Ok(Response::new(Empty {}));
            }
        };

        // Stop all shard actors
        let actor_factory = self
            .service_locator
            .get_actor_factory()
            .await
            .ok_or_else(|| Status::internal("Actor factory not available"))?;

        for shard_actor_id in &group.shard_actor_ids {
            if let Ok(shard_actor_id) = self.parse_canonical_actor_id(shard_actor_id) {
                let _ = actor_factory.stop_actor(&ctx, &shard_actor_id).await;
            }
        }

        // Remove from registry
        {
            let mut groups = self.shard_groups.write().await;
            groups.remove(&group_key);
        }

        self.unregister_from_task_router(&ctx, &req.group_id).await;

        tracing::info!(group_id = %req.group_id, "Deleted ShardGroup");

        Ok(Response::new(Empty {}))
    }

    /// The shard (id and actor) a partition key maps to under the group's partition strategy.
    async fn shard_for_partition_key(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        group_id: &str,
        partition_key: &[u8],
    ) -> Result<(u32, String), Status> {
        // Get group
        let group = self.scoped_shard_group(ctx, group_id).await?;

        // Calculate shard_id from partition_key using partition strategy
        use crate::actor_service::partition::calculate_shard_id;
        let shard_id = calculate_shard_id(
            partition_key,
            shard_group_config(&group).partition_strategy,
            shard_group_config(&group).shard_count,
            None, // group metadata carries no range boundaries; Range uses its no-boundary fallback
        )
        .map_err(|e| Status::invalid_argument(format!("Partition calculation failed: {}", e)))?;

        let shard_actor_id = group
            .shard_actor_ids
            .get(shard_id as usize)
            .ok_or_else(|| Status::internal(format!("Invalid shard_id {}", shard_id)))?
            .clone();
        Ok((shard_id, shard_actor_id))
    }

    /// Unregister from TaskRouter (if registered); a failure is only logged.
    async fn unregister_from_task_router(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        group_id: &str,
    ) {
        if let Some(task_router) = self.service_locator.get_task_router().await {
            if let Err(e) = task_router.unregister_group(ctx, group_id).await {
                tracing::warn!(
                    group_id = %group_id,
                    error = %e,
                    "Failed to unregister ShardGroup from TaskRouter (non-fatal)"
                );
            } else {
                tracing::debug!(
                    group_id = %group_id,
                    "Unregistered ShardGroup from TaskRouter"
                );
            }
        }
    }

    pub(super) async fn get_shard_group_rpc(
        &self,
        request: Request<GetShardGroupRequest>,
    ) -> Result<Response<GetShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();

        let group = self.scoped_shard_group(&ctx, &req.group_id).await?;

        Ok(Response::new(GetShardGroupResponse {
            request_id: req.request_id.clone(),
            group: Some(group),
        }))
    }

    pub(super) async fn scale_shard_group_rpc(
        &self,
        request: Request<ScaleShardGroupRequest>,
    ) -> Result<Response<ScaleShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let _ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let _req = request.into_inner();

        Err(Status::unimplemented("ScaleShardGroup not yet implemented"))
    }

    pub(super) async fn list_shard_groups_rpc(
        &self,
        request: Request<ListShardGroupsRequest>,
    ) -> Result<Response<ListShardGroupsResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();

        let groups = self.shard_groups.read().await;
        let filtered: Vec<ShardGroup> = groups
            .iter()
            .filter(|(key, _)| key.is_in_scope(&ctx))
            .map(|(_, g)| g)
            .filter(|g| {
                // Filter by actor_type if specified
                if !req.actor_type.is_empty() && g.actor_type != req.actor_type {
                    return false;
                }
                // Filter by state if specified
                if req.state != ShardGroupState::ShardGroupStateUnspecified as i32
                    && g.state != req.state
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();

        // Apply pagination
        let page = req.page.unwrap_or_default();
        let offset = page.offset as usize;
        let limit = page.limit as usize;
        let total_size = filtered.len();
        let has_next = offset + limit < total_size;

        let paginated: Vec<ShardGroup> = filtered.into_iter().skip(offset).take(limit).collect();

        Ok(Response::new(ListShardGroupsResponse {
            request_id: req.request_id.clone(),
            groups: paginated,
            page: Some(plexspaces_proto::common::v1::PageResponse {
                request_id: ulid::Ulid::new().to_string(),
                total_size: total_size as i32,
                total_size_known: true,
                offset: offset as i32,
                limit: limit as i32,
                has_next,
            }),
        }))
    }

    pub(super) async fn send_to_shard_rpc(
        &self,
        request: Request<SendToShardRequest>,
    ) -> Result<Response<SendToShardResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &Default::default())
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.message.iter())?;

        let (shard_id, shard_actor_id) = self
            .shard_for_partition_key(&ctx, &req.group_id, &req.partition_key)
            .await?;

        // Route message to shard actor
        let mut message = req
            .message
            .ok_or_else(|| Status::invalid_argument("message is required"))?;
        message.receiver_id = shard_actor_id.clone();

        let timeout = req.timeout.map(|d| {
            std::time::Duration::from_secs(d.seconds as u64)
                + std::time::Duration::from_nanos(d.nanos as u64)
        });

        let response_message = if req.wait_for_response {
            let (_, response) = self
                .route_message(ctx.clone(), &shard_actor_id, message, true, timeout)
                .await?;
            response
        } else {
            let _ = self
                .route_message(ctx.clone(), &shard_actor_id, message, false, None)
                .await?;
            None
        };

        record_node_shard_messages_sent(&ctx, self.local_node_id.as_str());

        Ok(Response::new(SendToShardResponse {
            request_id: req.request_id.clone(),
            shard_id,
            shard_actor_id,
            response: response_message,
        }))
    }
}
