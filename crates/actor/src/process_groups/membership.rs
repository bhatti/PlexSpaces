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

//! Membership changes of process groups: joining, leaving and the group's member count.

use prost::Message as ProstMessage;
use plexspaces_proto::processgroups::v1::{GroupMembership, ProcessGroup};
use tracing::{debug, trace, warn};

use super::{
    authorize_namespaces, count, count_error, merge_topics, ProcessGroupError,
    ProcessGroupRegistry,
};
use crate::{ActorId, RequestContext, RequestContextExt};

impl ProcessGroupRegistry {
    /// A fresh membership for `actor_id` in `group_name`, joined now and not yet counted.
    fn new_membership(
        &self,
        tenant_id: &str,
        group_name: &str,
        actor_id: &ActorId,
        topics: Vec<String>,
    ) -> GroupMembership {
        let now = chrono::Utc::now();
        GroupMembership {
            group_name: group_name.to_string(),
            tenant_id: tenant_id.to_string(),
            actor_id: actor_id.to_string(),
            node_id: self.node_id.clone(),
            join_count: 0,
            topics,
            joined_at: Some(prost_types::Timestamp {
                seconds: now.timestamp(),
                nanos: now.timestamp_subsec_nanos() as i32,
            }),
            last_heartbeat: None,
        }
    }

    /// Join a process group
    ///
    /// ## Arguments
    /// - `ctx`: RequestContext for tenant/namespace isolation
    /// - `group_name`: Group to join
    /// - `actor_id`: Actor to add to group
    /// - `topics`: Optional topics to subscribe to (empty = all topics)
    ///
    /// ## Semantics
    /// - Actor can join multiple groups
    /// - Actor can join same group multiple times (join_count tracked)
    /// - Must call leave() equal number of times to fully remove
    /// - Topics: If specified, actor only receives messages for subscribed topics
    ///
    /// ## Errors
    /// - `GroupNotFound`: Group doesn't exist (call create_group first)
    /// - `StorageError`: Backend storage failure
    pub async fn join_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &ActorId,
        topics: Vec<String>,
    ) -> Result<(), ProcessGroupError> {
        let start = std::time::Instant::now();
        let tenant_id = ctx.tenant_id();
        let _span = tracing::span!(tracing::Level::DEBUG, "process_group.join", group_name = %group_name, tenant_id = %tenant_id, actor_id = %actor_id, topics = ?topics);
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!("Joining process group");
        }

        authorize_namespaces(ctx, &[ctx.namespace(), actor_id.namespace()])?;

        let group_key = Self::group_key(tenant_id, group_name)?;
        if self.storage.get(ctx, &group_key).await?.is_none() {
            count_error(ctx, "plexspaces_process_groups_join_errors_total", "group_not_found");
            return Err(ProcessGroupError::GroupNotFound(group_name.to_string()));
        }

        // Joining again adds a count; the actor leaves the group only when it has left as often
        // as it joined.
        let membership_key = Self::membership_key(tenant_id, group_name, actor_id)?;
        let mut membership = match self.load_membership(ctx, &membership_key, "join").await? {
            Some(existing) => existing,
            None => self.new_membership(tenant_id, group_name, actor_id, topics.clone()),
        };
        merge_topics(&mut membership.topics, topics);
        membership.join_count += 1;
        self.storage
            .put(ctx, &membership_key, membership.encode_to_vec())
            .await?;

        if membership.join_count == 1 {
            self.update_member_count(ctx, group_name).await?;
        }

        record_completed("plexspaces_process_groups_joins_total", start, ctx);
        Ok(())
    }

    /// Leave a process group
    ///
    /// ## Arguments
    /// - `ctx`: RequestContext for tenant/namespace isolation
    /// - `group_name`: Group to leave
    /// - `actor_id`: Actor to remove from group
    ///
    /// ## Semantics
    /// - Decrements join_count
    /// - Actor fully removed when join_count reaches 0
    ///
    /// ## Errors
    /// - `ActorNotInGroup`: Actor not a member of this group
    pub async fn leave_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &ActorId,
    ) -> Result<(), ProcessGroupError> {
        let start = std::time::Instant::now();
        let tenant_id = ctx.tenant_id();
        let _span = tracing::span!(tracing::Level::DEBUG, "process_group.leave", group_name = %group_name, tenant_id = %tenant_id, actor_id = %actor_id);
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!("Leaving process group");
        }

        authorize_namespaces(ctx, &[ctx.namespace(), actor_id.namespace()])?;

        let membership_key = Self::membership_key(tenant_id, group_name, actor_id)?;
        let mut membership = self
            .load_membership(ctx, &membership_key, "leave")
            .await?
            .ok_or_else(|| {
                count_error(ctx, "plexspaces_process_groups_leave_errors_total", "actor_not_in_group");
                warn!("Actor not in group: {} (group: {})", actor_id, group_name);
                ProcessGroupError::ActorNotInGroup {
                    group_name: group_name.to_string(),
                    actor_id: actor_id.clone(),
                }
            })?;

        membership.join_count = membership.join_count.saturating_sub(1);
        let fully_removed = membership.join_count == 0;
        if fully_removed {
            self.storage.delete(ctx, &membership_key).await?;
        } else {
            self.storage
                .put(ctx, &membership_key, membership.encode_to_vec())
                .await?;
        }

        // The member count only changes when the actor is gone entirely.
        if fully_removed {
            self.update_member_count(ctx, group_name).await?;
        }

        record_completed("plexspaces_process_groups_leaves_total", start, ctx);
        Ok(())
    }

    /// Reads a stored membership, `None` when the actor has not joined. `operation` names the
    /// caller in the deserialization-error metric.
    async fn load_membership(
        &self,
        ctx: &RequestContext,
        membership_key: &str,
        operation: &'static str,
    ) -> Result<Option<GroupMembership>, ProcessGroupError> {
        let Some(bytes) = self.storage.get(ctx, membership_key).await? else {
            return Ok(None);
        };
        GroupMembership::decode(&bytes[..]).map(Some).map_err(|e| {
            let metric = if operation == "join" {
                "plexspaces_process_groups_join_errors_total"
            } else {
                "plexspaces_process_groups_leave_errors_total"
            };
            count_error(ctx, metric, "deserialization");
            ProcessGroupError::SerializationError(e.to_string())
        })
    }

    /// Recounts the members of the group in the caller's own scope (already authorized by the
    /// membership change that calls this).
    async fn update_member_count(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), ProcessGroupError> {
        let tenant_id = ctx.tenant_id();
        let group_key = Self::group_key(tenant_id, group_name)?;

        // Get group metadata
        let bytes = self
            .storage
            .get(ctx, &group_key)
            .await?
            .ok_or_else(|| ProcessGroupError::GroupNotFound(group_name.to_string()))?;

        let mut group = ProcessGroup::decode(&bytes[..])
            .map_err(|e| ProcessGroupError::SerializationError(e.to_string()))?;

        // Count members
        let membership_prefix = Self::membership_prefix(tenant_id, group_name)?;
        let member_keys = self.storage.list(ctx, &membership_prefix).await?;
        group.member_count = member_keys.len() as u32;

        // Update member_ids list
        group.member_ids.clear();
        for key in member_keys {
            if let Some(bytes) = self.storage.get(ctx, &key).await? {
                if let Ok(membership) = GroupMembership::decode(&bytes[..]) {
                    group.member_ids.push(membership.actor_id);
                }
            }
        }

        // Store updated group
        let value = group.encode_to_vec();
        self.storage.put(ctx, &group_key, value).await?;

        Ok(())
    }
}

/// Counts a completed membership operation and logs how long it took.
fn record_completed(total_metric: &'static str, start: std::time::Instant, ctx: &RequestContext) {
    let duration = start.elapsed();
    count(ctx, total_metric);
    if tracing::enabled!(tracing::Level::DEBUG) {
        debug!(duration_ms = duration.as_millis(), "Process group membership changed");
    }
}
