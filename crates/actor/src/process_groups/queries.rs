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

//! Read side of process groups: membership queries and publish recipient resolution.

use plexspaces_proto::processgroups::v1::GroupMembership;
use prost::Message as ProstMessage;
use tracing::{debug, trace, warn};

use super::{authorize_namespaces, count, count_error, ProcessGroupError, ProcessGroupRegistry};
use crate::{ActorId, RequestContext, RequestContextExt};

impl ProcessGroupRegistry {
    /// Members of the group on all nodes. Costs one store read per member.
    /// Records with an unparsable actor id are skipped with a warning.
    ///
    /// # Errors
    /// `GroupNotFound` if the group does not exist.
    pub async fn get_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<ActorId>, ProcessGroupError> {
        let tenant_id = ctx.tenant_id();
        authorize_namespaces(ctx, &[ctx.namespace()])?;

        let group_key = Self::group_key(tenant_id, group_name)?;
        if self.storage.get(ctx, &group_key).await?.is_none() {
            return Err(ProcessGroupError::GroupNotFound(group_name.to_string()));
        }

        let membership_prefix = Self::membership_prefix(tenant_id, group_name)?;
        let keys = self.storage.list(ctx, &membership_prefix).await?;

        let mut members = Vec::new();
        for key in keys {
            if let Some(bytes) = self.storage.get(ctx, &key).await? {
                if let Ok(membership) = GroupMembership::decode(&bytes[..]) {
                    match ActorId::from_canonical(&membership.actor_id) {
                        Ok(actor_id) => members.push(actor_id),
                        Err(error) => {
                            warn!(
                                actor_id = %membership.actor_id,
                                group_name = %group_name,
                                error = %error,
                                "Skipping process-group membership with invalid canonical actor id"
                            );
                        }
                    }
                }
            }
        }

        Ok(members)
    }

    /// Members that joined through this node. Reads every member record, then filters by node id.
    ///
    /// # Errors
    /// `GroupNotFound` if the group does not exist.
    pub async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<ActorId>, ProcessGroupError> {
        let tenant_id = ctx.tenant_id();
        authorize_namespaces(ctx, &[ctx.namespace()])?;

        let group_key = Self::group_key(tenant_id, group_name)?;
        if self.storage.get(ctx, &group_key).await?.is_none() {
            return Err(ProcessGroupError::GroupNotFound(group_name.to_string()));
        }

        let membership_prefix = Self::membership_prefix(tenant_id, group_name)?;
        let keys = self.storage.list(ctx, &membership_prefix).await?;

        let mut local_members = Vec::new();
        for key in keys {
            if let Some(bytes) = self.storage.get(ctx, &key).await? {
                if let Ok(membership) = GroupMembership::decode(&bytes[..]) {
                    if membership.node_id == self.node_id {
                        match ActorId::from_canonical(&membership.actor_id) {
                            Ok(actor_id) => local_members.push(actor_id),
                            Err(error) => {
                                warn!(
                                    actor_id = %membership.actor_id,
                                    group_name = %group_name,
                                    error = %error,
                                    "Skipping local process-group membership with invalid canonical actor id"
                                );
                            }
                        }
                    }
                }
            }
        }

        Ok(local_members)
    }

    /// Names of the groups in the tenant and namespace of `ctx`.
    pub async fn list_groups(
        &self,
        ctx: &RequestContext,
    ) -> Result<Vec<String>, ProcessGroupError> {
        let tenant_id = ctx.tenant_id();
        authorize_namespaces(ctx, &[ctx.namespace()])?;
        let mut all_groups = Vec::new();

        let prefix = format!("tenant:{}:group:", tenant_id);
        let keys = self.storage.list(ctx, &prefix).await?;

        for key in keys {
            if let Some(group_name) = key.strip_prefix(&prefix) {
                // Member keys also match the prefix; group names cannot contain ":member:".
                if !group_name.contains(":member:") {
                    all_groups.push(group_name.to_string());
                }
            }
        }

        Ok(all_groups)
    }

    /// Returns the actors a message published to the group should be sent to. It sends nothing
    /// itself, and a returned actor may be offline.
    ///
    /// With `topic`, only members subscribed to it (or to all topics) are returned.
    ///
    /// # Errors
    /// `GroupNotFound` if the group does not exist.
    pub async fn recipients_for_publish(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
    ) -> Result<Vec<ActorId>, ProcessGroupError> {
        let start = std::time::Instant::now();
        let tenant_id = ctx.tenant_id();
        authorize_namespaces(ctx, &[ctx.namespace()])?;
        if tracing::enabled!(tracing::Level::TRACE) {
            trace!("Resolving process group recipients");
        }

        let group_key = Self::group_key(tenant_id, group_name)?;
        if self.storage.get(ctx, &group_key).await?.is_none() {
            count_error(
                ctx,
                "plexspaces_process_groups_publish_errors_total",
                "group_not_found",
            );
            warn!("Group not found: {}", group_name);
            return Err(ProcessGroupError::GroupNotFound(group_name.to_string()));
        }

        let membership_prefix = Self::membership_prefix(tenant_id, group_name)?;
        let mut recipients = Vec::new();
        for key in self.storage.list(ctx, &membership_prefix).await? {
            let Some(bytes) = self.storage.get(ctx, &key).await? else {
                continue;
            };
            let Ok(membership) = GroupMembership::decode(&bytes[..]) else {
                continue;
            };
            if !subscribed_to(&membership, topic) {
                continue;
            }
            match ActorId::from_canonical(&membership.actor_id) {
                Ok(actor_id) => recipients.push(actor_id),
                Err(error) => warn!(
                    actor_id = %membership.actor_id,
                    group_name = %group_name,
                    error = %error,
                    "Skipping publish recipient with invalid canonical actor id"
                ),
            }
        }

        let duration = start.elapsed();
        let fanout_size = recipients.len();
        count(ctx, "plexspaces_process_groups_publish_total");
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                duration_ms = duration.as_millis(),
                fanout_size = fanout_size,
                topic = ?topic,
                "Message published to process group"
            );
        }

        Ok(recipients)
    }
}

/// Whether a member receives a message published on `topic`: with no topic everyone does, and a
/// member without subscriptions receives every topic.
fn subscribed_to(membership: &GroupMembership, topic: Option<&str>) -> bool {
    match topic {
        Some(topic) => membership.topics.is_empty() || membership.topics.iter().any(|t| t == topic),
        None => true,
    }
}
