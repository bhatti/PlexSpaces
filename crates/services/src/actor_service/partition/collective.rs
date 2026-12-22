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

//! Collective operations over a ShardGroup built on the parallel fan-out: broadcast, reduce,
//! all-reduce and barrier.

use std::time::Duration;

use plexspaces_actor::parallel::{
    barrier_message, build_collective_message, missing_shard_ids, reduce_values,
    required_barrier_acks, resolve_barrier_round, resolve_timeout, scatter_stats_from_results,
    select_collective_value, shard_group_config, shard_query_responses_from_results,
    COLLECTIVE_OP_HEADER,
};
use plexspaces_actor::RequestContext;
use plexspaces_proto::actor::v1::{
    AllReduceShardGroupRequest, AllReduceShardGroupResponse, BarrierShardGroupRequest,
    BarrierShardGroupResponse, BroadcastShardGroupRequest, BroadcastShardGroupResponse,
    ReduceShardGroupRequest, ReduceShardGroupResponse,
};
use tonic::Status;

use super::key::{is_stopping, shard_group_not_found, shard_group_stopping, ShardGroupKey};
use super::scatter::timeout_or;
use crate::actor_service::ActorServiceImpl;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Most barrier ids a group records a round for. A guest names the id and each one stays in the
/// group for its life, so the count is capped; the rounds of a known id keep running.
pub(in crate::actor_service) const MAX_BARRIERS_PER_GROUP: usize = 1_000;

/// Longest barrier id in bytes. Each recorded id and every barrier message carries it, so a guest
/// cannot make the group's state or the shard traffic as large as it likes.
pub(in crate::actor_service) const MAX_BARRIER_ID_BYTES: usize = 256;

impl ActorServiceImpl {
    pub(in crate::actor_service) async fn broadcast_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: BroadcastShardGroupRequest,
    ) -> Result<BroadcastShardGroupResponse, BoxError> {
        Self::authorize_messages(ctx, req.message.iter())?;
        let request_id = req.request_id.clone();
        let group = self.scoped_shard_group(ctx, &req.group_id).await?;
        let timeout = timeout_or(req.timeout, Duration::from_secs(5));
        let message = req.message.ok_or("message is required")?;
        let results = self
            .parallel_operation_unified(
                ctx.clone(),
                req.group_id.clone(),
                group.shard_actor_ids.clone(),
                message,
                timeout,
                "BROADCAST_SHARD_GROUP",
                None,
            )
            .await?;
        let stats = scatter_stats_from_results(shard_group_config(&group).shard_count, &results);
        if stats.shards_responded < req.min_acks {
            return Err(format!(
                "Broadcast failed: only {} shards acknowledged, minimum required: {}",
                stats.shards_responded, req.min_acks
            )
            .into());
        }
        Ok(BroadcastShardGroupResponse {
            request_id,
            shard_responses: shard_query_responses_from_results(results),
            stats: Some(stats),
        })
    }

    pub(in crate::actor_service) async fn reduce_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: ReduceShardGroupRequest,
    ) -> Result<ReduceShardGroupResponse, BoxError> {
        Self::authorize_messages(ctx, req.map_function.iter())?;
        let request_id = req.request_id.clone();
        let group = self.scoped_shard_group(ctx, &req.group_id).await?;
        let timeout = timeout_or(req.timeout, Duration::from_secs(5));
        let map_function = req.map_function.ok_or("map_function is required")?;
        let results = self
            .parallel_operation_unified(
                ctx.clone(),
                req.group_id.clone(),
                group.shard_actor_ids.clone(),
                map_function,
                timeout,
                "REDUCE_SHARD_GROUP",
                None,
            )
            .await?;
        let stats = scatter_stats_from_results(shard_group_config(&group).shard_count, &results);
        if stats.shards_responded < req.min_responses {
            return Err(format!(
                "Reduce failed: only {} shards responded, minimum required: {}",
                stats.shards_responded, req.min_responses
            )
            .into());
        }
        let mut values = Vec::new();
        for (_shard_id, _actor_id, _latency, success, _error, response) in &results {
            if *success {
                let response = response
                    .as_ref()
                    .ok_or("Missing shard response for successful reduction")?;
                values.push(select_collective_value(response, req.target.as_ref())?);
            }
        }
        let reduced_value = reduce_values(values, req.reduction)?;
        let result = build_collective_message(
            "collective",
            serde_json::to_vec(&reduced_value)?,
            std::collections::HashMap::from([
                (COLLECTIVE_OP_HEADER.to_string(), "reduce".to_string()),
                ("plexspaces-group-id".to_string(), req.group_id.clone()),
            ]),
        );
        Ok(ReduceShardGroupResponse {
            request_id,
            result: Some(result),
            shard_responses: shard_query_responses_from_results(results),
            stats: Some(stats),
        })
    }

    pub(in crate::actor_service) async fn all_reduce_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: AllReduceShardGroupRequest,
    ) -> Result<AllReduceShardGroupResponse, BoxError> {
        // Authorized by the reduce and broadcast steps below.
        let request_id = req.request_id.clone();
        let reduce_req = ReduceShardGroupRequest {
            request_id: ulid::Ulid::new().to_string(),
            group_id: req.group_id.clone(),
            map_function: req.map_function.clone(),
            timeout: req.timeout,
            min_responses: req.min_responses,
            reduction: req.reduction,
            target: req.target.clone(),
        };
        let reduce_resp = self.reduce_shard_group_internal(ctx, reduce_req).await?;
        let reduced_message = reduce_resp
            .result
            .clone()
            .ok_or("AllReduce failed to produce reduced result")?;
        let mut broadcast_message = reduced_message.clone();
        broadcast_message.message_type = "event".to_string();
        broadcast_message.headers.insert(
            COLLECTIVE_OP_HEADER.to_string(),
            "all-reduce-result".to_string(),
        );
        let broadcast_resp = self
            .broadcast_shard_group_internal(
                ctx,
                BroadcastShardGroupRequest {
                    request_id: ulid::Ulid::new().to_string(),
                    group_id: req.group_id,
                    message: Some(broadcast_message),
                    timeout: req.timeout,
                    min_acks: req.min_responses,
                },
            )
            .await?;
        Ok(AllReduceShardGroupResponse {
            request_id,
            result: Some(reduced_message),
            shard_responses: broadcast_resp.shard_responses,
            stats: broadcast_resp.stats,
        })
    }

    /// Resolves the round of a barrier against one consistent snapshot of the group, returning
    /// it with the shards to drain.
    async fn barrier_round_and_shards(
        &self,
        key: &ShardGroupKey,
        req: &BarrierShardGroupRequest,
    ) -> Result<(u64, Vec<String>), BoxError> {
        let groups = self.shard_groups.read().await;
        let group = groups
            .get(key)
            .ok_or_else(|| shard_group_not_found(&req.group_id))?;
        if is_stopping(group) {
            return Err(shard_group_stopping().into());
        }
        if !group.barrier_rounds.contains_key(&req.barrier_id)
            && group.barrier_rounds.len() >= MAX_BARRIERS_PER_GROUP
        {
            return Err(Status::resource_exhausted(format!(
                "group {} already records {MAX_BARRIERS_PER_GROUP} barrier ids",
                req.group_id
            ))
            .into());
        }
        let last_completed = group
            .barrier_rounds
            .get(&req.barrier_id)
            .copied()
            .unwrap_or(0);
        let round = resolve_barrier_round(last_completed, req.round)
            .map_err(Status::failed_precondition)?;
        Ok((round, group.shard_actor_ids.clone()))
    }

    /// Runs one barrier round: the shards must acknowledge a framework barrier message, which
    /// the actor runtime answers in mailbox order, so an ack proves all earlier messages to that
    /// shard were processed. It returns once `min_acks` shards (all when 0) have acked; the
    /// others are reported in `missing_shard_ids`.
    ///
    /// A barrier is a drain of this coordinator's view of the shard mailboxes, not a rendezvous
    /// between coordinators: concurrent coordinators each run their own drain. The round is
    /// resolved against one consistent snapshot of the group state, so concurrent callers need
    /// no reservation: equal explicit rounds, or round 0 while that round is still the next
    /// one, resolve to the same round and all succeed. It is recorded only when the barrier
    /// succeeds, and never lowered, so a failed barrier can be retried with the same round.
    ///
    /// # Errors
    /// `NOT_FOUND` for an unknown group in the caller's scope, `INVALID_ARGUMENT` for an empty
    /// barrier id or `min_acks` above the shard count, `FAILED_PRECONDITION` (as a boxed
    /// `Status`) for a group without shards, an out-of-sequence round, or fewer acks than
    /// required; the message lists the shards that did not ack.
    pub(in crate::actor_service) async fn barrier_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: BarrierShardGroupRequest,
    ) -> Result<BarrierShardGroupResponse, BoxError> {
        if req.barrier_id.is_empty() {
            return Err(Status::invalid_argument("barrier_id is required").into());
        }
        if req.barrier_id.len() > MAX_BARRIER_ID_BYTES {
            return Err(Status::invalid_argument(format!(
                "barrier_id must be at most {MAX_BARRIER_ID_BYTES} bytes"
            ))
            .into());
        }
        let key = ShardGroupKey::new(ctx, &req.group_id);
        let (round, shard_actor_ids) = self.barrier_round_and_shards(&key, &req).await?;
        let shard_count = shard_actor_ids.len();
        if shard_count == 0 {
            return Err(Status::failed_precondition(format!(
                "group {} has no shards to barrier",
                req.group_id
            ))
            .into());
        }
        let required = required_barrier_acks(req.min_acks, shard_count);
        if required as usize > shard_count {
            return Err(Status::invalid_argument(format!(
                "min_acks {required} exceeds the {shard_count} shards of group {}",
                req.group_id
            ))
            .into());
        }
        let results = self
            .parallel_operation_unified(
                ctx.clone(),
                req.group_id.clone(),
                shard_actor_ids,
                barrier_message(&req.barrier_id, round),
                resolve_timeout(req.timeout.as_ref()),
                "BARRIER_SHARD_GROUP",
                Some(required as usize),
            )
            .await?;
        let stats = scatter_stats_from_results(shard_count as u32, &results);
        let missing_shard_ids = missing_shard_ids(&results);
        if stats.shards_responded < required {
            return Err(Status::failed_precondition(format!(
                "barrier {} round {round} failed: {} of {required} required shards arrived; missing {missing_shard_ids:?}",
                req.barrier_id, stats.shards_responded
            ))
            .into());
        }
        if let Some(group) = self.shard_groups.write().await.get_mut(&key) {
            // Concurrent first rounds of new ids may all have passed the check at the start.
            if group.barrier_rounds.contains_key(&req.barrier_id)
                || group.barrier_rounds.len() < MAX_BARRIERS_PER_GROUP
            {
                let recorded = group
                    .barrier_rounds
                    .entry(req.barrier_id.clone())
                    .or_insert(0);
                *recorded = (*recorded).max(round);
            }
        }
        Ok(BarrierShardGroupResponse {
            request_id: req.request_id,
            round,
            arrived_shards: stats.shards_responded,
            missing_shard_ids,
            shard_responses: shard_query_responses_from_results(results),
            stats: Some(stats),
        })
    }
}
