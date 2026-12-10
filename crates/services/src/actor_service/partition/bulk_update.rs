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

//! Bulk update of a ShardGroup: route each keyed update to its shard by the group's partition
//! strategy and deliver each shard's updates from one task.

use std::collections::HashMap;
use std::time::Duration;

use futures::future::join_all;
use plexspaces_actor::parallel::{resolve_timeout, shard_group_config};
use plexspaces_actor::{ActorRegistry, RequestContext};
use plexspaces_proto::actor::v1::{
    BulkUpdateShardGroupRequest, BulkUpdateShardGroupResponse, ShardGroup, ShardUpdateStats,
};
use plexspaces_proto::common::v1::Message;
use tonic::Status;

use super::parallel::request_message_id;
use super::strategies::calculate_shard_id;
use crate::actor_service::ActorServiceImpl;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What one shard's delivery task reports: `(shard_id, succeeded, failed, sent)`.
type ShardOutcome = (u32, u32, u32, u32);

/// Groups the keyed updates by the shard their partition key maps to, addressing each message
/// to that shard's actor.
fn updates_by_shard(
    group: &ShardGroup,
    updates: HashMap<String, Message>,
) -> Result<HashMap<u32, Vec<(String, Message)>>, BoxError> {
    let mut updates_by_shard: HashMap<u32, Vec<(String, Message)>> = HashMap::new();
    for (partition_key_str, mut message) in updates {
        let partition_key = partition_key_str.as_bytes();
        let shard_id = calculate_shard_id(
            partition_key,
            shard_group_config(group).partition_strategy,
            shard_group_config(group).shard_count,
            None,
        )
        .map_err(|e| format!("Partition calculation failed: {}", e))?;

        let shard_actor_id = group
            .shard_actor_ids
            .get(shard_id as usize)
            .ok_or_else(|| format!("Invalid shard_id {}", shard_id))?
            .clone();

        message.id = request_message_id(&message.id);

        message.receiver_id = shard_actor_id.clone();
        updates_by_shard
            .entry(shard_id)
            .or_default()
            .push((partition_key_str, message));
    }
    Ok(updates_by_shard)
}

/// Delivers one shard's updates in order and counts the ones that were accepted (`ask` when
/// `wait_for_responses`, `tell` otherwise).
async fn deliver_shard_updates(
    registry: std::sync::Arc<ActorRegistry>,
    ctx: RequestContext,
    shard_id: u32,
    updates: Vec<(String, Message)>,
    wait_for_responses: bool,
    timeout: Duration,
) -> ShardOutcome {
    let mut succeeded = 0u32;
    let mut failed = 0u32;

    for (_key, mut message) in updates.clone() {
        message.id = request_message_id(&message.id);
        let receiver_id = message.receiver_id.clone();
        let actor_id = match plexspaces_actor::ActorId::from_canonical(&receiver_id) {
            Ok(id) => id,
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        let route_result = if wait_for_responses {
            registry
                .ask(&ctx, &actor_id, message, timeout)
                .await
                .map(|_| ())
        } else {
            registry.tell(&ctx, &actor_id, message).await
        };
        if route_result.is_ok() {
            succeeded += 1;
        } else {
            failed += 1;
        }
    }

    (shard_id, succeeded, failed, updates.len() as u32)
}

impl ActorServiceImpl {
    /// Internal implementation of bulk_update_shard_group
    pub(in crate::actor_service) async fn bulk_update_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: BulkUpdateShardGroupRequest,
    ) -> Result<BulkUpdateShardGroupResponse, BoxError> {
        Self::authorize_messages(ctx, req.updates.values())?;
        let group = self.scoped_shard_group(ctx, &req.group_id).await?;

        let request_id = req.request_id.clone();
        let timeout = resolve_timeout(req.timeout.as_ref());

        let updates_by_shard = updates_by_shard(&group, req.updates)?;

        let mut handles = Vec::new();
        for (shard_id, updates) in updates_by_shard {
            let registry_for_shard = self
                .service_locator
                .actor_registry()
                .await
                .ok_or_else(|| Status::internal("ActorRegistry not available"))?;
            handles.push(tokio::spawn(deliver_shard_updates(
                registry_for_shard,
                ctx.clone(),
                shard_id,
                updates,
                req.wait_for_responses,
                timeout,
            )));
        }

        let results = tokio::time::timeout(timeout, join_all(handles))
            .await
            .map_err(|_| "Bulk update timeout")?;

        Ok(summarize_bulk_update(
            request_id,
            &group,
            results
                .into_iter()
                .map(|result| result.unwrap_or((0, 0, 0, 0))),
        ))
    }
}

/// Totals the per-shard outcomes into the response.
fn summarize_bulk_update(
    request_id: String,
    group: &ShardGroup,
    outcomes: impl Iterator<Item = ShardOutcome>,
) -> BulkUpdateShardGroupResponse {
    let mut total_sent = 0u32;
    let mut total_succeeded = 0u32;
    let mut total_failed = 0u32;
    let mut shard_stats = Vec::new();

    for (shard_id, succeeded, failed, sent) in outcomes {
        total_sent += sent;
        total_succeeded += succeeded;
        total_failed += failed;

        let shard_actor_id = group
            .shard_actor_ids
            .get(shard_id as usize)
            .cloned()
            .unwrap_or_default();

        shard_stats.push(ShardUpdateStats {
            shard_id,
            shard_actor_id,
            updates_sent: sent,
            updates_succeeded: succeeded,
            updates_failed: failed,
        });
    }

    BulkUpdateShardGroupResponse {
        request_id,
        updates_sent: total_sent,
        updates_succeeded: total_succeeded,
        updates_failed: total_failed,
        shard_stats,
        errors: Vec::new(),
    }
}
