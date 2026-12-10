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

//! The node's ShardGroup registry key and the scoped lookup every group operation starts with,
//! so tenant and namespace isolation is enforced in one place.

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::{ShardGroup, ShardGroupState};
use tonic::Status;

use crate::actor_service::ActorServiceImpl;

/// Key of the node's ShardGroup registry: groups are isolated per tenant and namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShardGroupKey {
    tenant_id: String,
    namespace: String,
    group_id: String,
}

impl ShardGroupKey {
    /// Key for `group_id` in the tenant and namespace of `ctx`.
    pub fn new(ctx: &RequestContext, group_id: &str) -> Self {
        Self {
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            group_id: group_id.to_string(),
        }
    }

    /// Whether the group belongs to the tenant and namespace of `ctx`.
    pub fn is_in_scope(&self, ctx: &RequestContext) -> bool {
        self.tenant_id == ctx.tenant_id() && self.namespace == ctx.namespace()
    }

    /// Whether the group belongs to `tenant_id` and `namespace`.
    pub fn is_in(&self, tenant_id: &str, namespace: &str) -> bool {
        self.tenant_id == tenant_id && self.namespace == namespace
    }

    /// The group id within its scope.
    pub fn group_id(&self) -> &str {
        &self.group_id
    }
}

/// The `NOT_FOUND` status for a group that does not exist in the caller's scope.
pub(super) fn shard_group_not_found(group_id: &str) -> Status {
    Status::not_found(format!("ShardGroup {group_id} not found"))
}

/// The one text of every refusal of an operation on a group that is being stopped.
pub(in crate::actor_service) const STOPPING_REFUSAL: &str =
    "The ShardGroup is being stopped; delete it again to finish";

/// The `FAILED_PRECONDITION` status for an operation on a group in `ShardGroupStateStopping`.
pub(in crate::actor_service) fn shard_group_stopping() -> Status {
    Status::failed_precondition(STOPPING_REFUSAL)
}

/// Whether `group` is being stopped by a delete.
pub(in crate::actor_service) fn is_stopping(group: &ShardGroup) -> bool {
    group.state == ShardGroupState::ShardGroupStateStopping as i32
}

impl ActorServiceImpl {
    /// Looks up a ShardGroup in the caller's tenant and namespace.
    ///
    /// # Errors
    /// `NOT_FOUND` when no such group exists in the caller's scope; a group of another scope
    /// is indistinguishable from a missing one. `FAILED_PRECONDITION` while the group is being
    /// stopped: every reader goes through here, so a delete that left shards running cannot be
    /// used through the group (only a delete may touch it).
    pub(in crate::actor_service) async fn scoped_shard_group(
        &self,
        ctx: &RequestContext,
        group_id: &str,
    ) -> Result<ShardGroup, Status> {
        let group = self
            .shard_groups
            .read()
            .await
            .get(&ShardGroupKey::new(ctx, group_id))
            .cloned()
            .ok_or_else(|| shard_group_not_found(group_id))?;
        if is_stopping(&group) {
            return Err(shard_group_stopping());
        }
        Ok(group)
    }
}
