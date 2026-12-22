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

use std::collections::HashMap;

use plexspaces_scheduler::{RoutingStrategy, TaskRouterError};
use tonic::{Request, Response, Status};

use plexspaces_actor::monitoring::record_node_shard_messages_sent;
use plexspaces_actor::parallel::shard_group_config;
use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, AllReduceShardGroupResponse, BarrierShardGroupRequest,
    BarrierShardGroupResponse, BroadcastShardGroupRequest, BroadcastShardGroupResponse,
    BulkUpdateShardGroupRequest, BulkUpdateShardGroupResponse, CreateShardGroupRequest,
    CreateShardGroupResponse, DeleteShardGroupRequest, GetShardGroupRequest, GetShardGroupResponse,
    ListShardGroupsRequest, ListShardGroupsResponse, LoadBalancingStrategy, MapShardGroupRequest,
    MapShardGroupResponse, ReduceShardGroupRequest, ReduceShardGroupResponse,
    ScaleShardGroupRequest, ScaleShardGroupResponse, ScatterGatherRequest, ScatterGatherResponse,
    SendToShardRequest, SendToShardResponse, ShardGroup, ShardGroupState, SpawnActorsRequest,
    SpawnActorsResponse,
};
use plexspaces_proto::common::v1::Empty;

use super::partition;
use super::service::ActorServiceImpl;

/// Maps a ShardGroup operation error to a gRPC status: a `Status` raised by the operation
/// (NOT_FOUND, FAILED_PRECONDITION, ...), a registry error (its fixed texts) and a reduction
/// error (the shards' data cannot be reduced as asked: FAILED_PRECONDITION) are passed through;
/// anything else is INTERNAL.
fn shard_group_status(operation: &str, error: Box<dyn std::error::Error + Send + Sync>) -> Status {
    let error = match error.downcast::<Status>() {
        Ok(status) => return *status,
        Err(error) => error,
    };
    let error = match error.downcast::<plexspaces_actor::ActorRegistryError>() {
        Ok(registry_error) => return Status::from(*registry_error),
        Err(error) => error,
    };
    match error.downcast::<plexspaces_actor::parallel::ReductionError>() {
        Ok(reduction) => Status::failed_precondition(reduction.to_string()),
        Err(error) => crate::internal_failure::internal_failure(operation, &error),
    }
}

/// How a `SendToShard` request names its shard.
#[derive(Debug, PartialEq)]
enum ShardSelector {
    /// The partition key, through the group's partition strategy.
    PartitionKey,
    /// A load-balancing strategy, through the task router.
    LoadBalancing(RoutingStrategy),
}

/// The selector of a `SendToShard` request: exactly one of a non-empty partition key and a
/// load-balancing strategy. A request that names both would have two answers, and one that
/// names neither none, so both are `INVALID_ARGUMENT`.
fn send_to_shard_selector(req: &SendToShardRequest) -> Result<ShardSelector, Status> {
    let strategy = LoadBalancingStrategy::try_from(req.load_balancing).map_err(|_| {
        Status::invalid_argument(format!(
            "Unknown load_balancing value {}",
            req.load_balancing
        ))
    })?;
    let routing = match strategy {
        LoadBalancingStrategy::LoadBalancingUnspecified => None,
        LoadBalancingStrategy::LoadBalancingRoundRobin => Some(RoutingStrategy::RoundRobin),
        LoadBalancingStrategy::LoadBalancingLeastLoaded => Some(RoutingStrategy::LeastLoaded),
        LoadBalancingStrategy::LoadBalancingRandom => Some(RoutingStrategy::Random),
    };
    match (req.partition_key.is_empty(), routing) {
        (false, None) => Ok(ShardSelector::PartitionKey),
        (true, Some(strategy)) => Ok(ShardSelector::LoadBalancing(strategy)),
        (false, Some(_)) => Err(Status::invalid_argument(
            "Set either partition_key or load_balancing, not both",
        )),
        (true, None) => Err(Status::invalid_argument(
            "One of partition_key and load_balancing is required",
        )),
    }
}

impl ActorServiceImpl {
    pub(super) async fn create_shard_group_rpc(
        &self,
        request: Request<CreateShardGroupRequest>,
    ) -> Result<Response<CreateShardGroupResponse>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;

        let req = request.into_inner();

        // The group turns STOPPING before any shard is stopped, so no operation uses a group
        // that is half stopped. Every attempt unregisters it (idempotent), so a dropped first
        // attempt or a failed unregistration cannot leave the group routable.
        let group_key = partition::ShardGroupKey::new(&ctx, &req.group_id);
        let group = {
            let mut groups = self.shard_groups.write().await;
            match groups.get_mut(&group_key) {
                Some(group) => {
                    group.state = ShardGroupState::ShardGroupStateStopping as i32;
                    group.clone()
                }
                // Idempotent: succeed if group doesn't exist
                None => return Ok(Response::new(Empty {})),
            }
        };
        self.unregister_from_task_router(&ctx, &req.group_id).await;

        // Stop all shard actors
        let actor_factory = self
            .service_locator
            .get_actor_factory()
            .await
            .ok_or_else(|| Status::internal("Actor factory not available"))?;

        let running = self
            .stop_spawned_shards(&ctx, &actor_factory, &group.shard_actor_ids)
            .await;
        if !running.is_empty() {
            // Keep the group STOPPING with its whole shard list so a retry stops what still runs;
            // rejected: removing it (the running shards would have nothing that names them).
            tracing::warn!(group_id = %req.group_id, shards_running = running.len(), "Delete left shards running");
            return Err(Status::unavailable(partition::create::SHARDS_NOT_STOPPED));
        }

        self.shard_groups.write().await.remove(&group_key);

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

    /// The shard (id and actor) the task router selects for `strategy`, with the real mailbox
    /// depth of the group's members on this node as the load of `LeastLoaded`.
    async fn shard_for_load_balancing(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        group_id: &str,
        strategy: RoutingStrategy,
    ) -> Result<(u32, String), Status> {
        let group = self.scoped_shard_group(ctx, group_id).await?;
        let router = self
            .service_locator
            .get_task_router()
            .await
            .ok_or_else(|| Status::failed_precondition("The task router is not available"))?;
        let queue_depths = if strategy == RoutingStrategy::LeastLoaded {
            self.local_queue_depths(ctx, &group.shard_actor_ids).await
        } else {
            HashMap::new()
        };
        let shard_actor_id = router
            .select_shard_actor(ctx, group_id, strategy, &queue_depths)
            .await
            .map_err(|e| match e {
                TaskRouterError::GroupNotFound(_) | TaskRouterError::NoActorsInGroup(_) => {
                    Status::failed_precondition(format!(
                        "The ShardGroup is not routable by load balancing: {e}"
                    ))
                }
                other => crate::internal_failure::internal_failure("task router selection", &other),
            })?;
        let shard_id = group
            .shard_actor_ids
            .iter()
            .position(|id| *id == shard_actor_id)
            .ok_or_else(|| Status::internal("The task router selected an unknown shard"))?;
        Ok((shard_id as u32, shard_actor_id))
    }

    /// Mailbox depth of each shard actor that lives on this node and has a live mailbox. A
    /// shard on another node is left out: its depth is not readable here (the router then uses
    /// the last depth reported for it, else 0).
    async fn local_queue_depths(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        shard_actor_ids: &[String],
    ) -> HashMap<String, u32> {
        let Some(registry) = self.service_locator.actor_registry().await else {
            return HashMap::new();
        };
        let mut depths = HashMap::new();
        for shard_actor_id in shard_actor_ids {
            let Ok(id) = plexspaces_actor::ActorId::from_canonical(shard_actor_id) else {
                continue;
            };
            if id.node_id() != self.local_node_id {
                continue;
            }
            if let Some(depth) = registry.queue_depth(ctx, &id).await {
                depths.insert(
                    shard_actor_id.clone(),
                    u32::try_from(depth).unwrap_or(u32::MAX),
                );
            }
        }
        depths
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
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
            .map(|mut group| {
                // The state is observable; the shards of a group being stopped are not.
                if partition::is_stopping(&group) {
                    group.shard_actor_ids.clear();
                }
                group
            })
            .collect();

        // Apply pagination
        let page = req.page.unwrap_or_default();
        let (offset, limit) = plexspaces_common::page_window(page.offset, page.limit)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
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
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;
        let req = request.into_inner();
        Self::authorize_messages(&ctx, req.message.iter())?;

        let (shard_id, shard_actor_id) = match send_to_shard_selector(&req)? {
            ShardSelector::PartitionKey => {
                self.shard_for_partition_key(&ctx, &req.group_id, &req.partition_key)
                    .await?
            }
            ShardSelector::LoadBalancing(strategy) => {
                self.shard_for_load_balancing(&ctx, &req.group_id, strategy)
                    .await?
            }
        };

        // Route message to shard actor
        let mut message = req
            .message
            .ok_or_else(|| Status::invalid_argument("message is required"))?;
        message.receiver_id = shard_actor_id.clone();

        let timeout = req
            .timeout
            .as_ref()
            .map(plexspaces_actor::parallel::clamp_proto_timeout);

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

#[cfg(test)]
mod tests {
    use super::*;

    fn request(partition_key: &[u8], load_balancing: i32) -> SendToShardRequest {
        SendToShardRequest {
            partition_key: partition_key.to_vec(),
            load_balancing,
            ..Default::default()
        }
    }

    #[test]
    fn a_key_alone_routes_by_key() {
        assert_eq!(
            send_to_shard_selector(&request(b"k", 0)).unwrap(),
            ShardSelector::PartitionKey
        );
    }

    #[test]
    fn a_strategy_alone_routes_by_load() {
        for (value, expected) in [
            (
                LoadBalancingStrategy::LoadBalancingRoundRobin,
                RoutingStrategy::RoundRobin,
            ),
            (
                LoadBalancingStrategy::LoadBalancingLeastLoaded,
                RoutingStrategy::LeastLoaded,
            ),
            (
                LoadBalancingStrategy::LoadBalancingRandom,
                RoutingStrategy::Random,
            ),
        ] {
            assert_eq!(
                send_to_shard_selector(&request(b"", value as i32)).unwrap(),
                ShardSelector::LoadBalancing(expected)
            );
        }
    }

    #[test]
    fn both_or_neither_or_an_unknown_strategy_is_invalid_argument() {
        let round_robin = LoadBalancingStrategy::LoadBalancingRoundRobin as i32;
        for req in [
            request(b"k", round_robin),
            request(b"", 0),
            request(b"", 99),
        ] {
            let status = send_to_shard_selector(&req).expect_err("must be rejected");
            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        }
    }
}
