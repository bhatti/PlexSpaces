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

//! The in-process `ProcessGroupService` trait implementation of [`ProcessGroupServiceImpl`]
//! (the surface actors use through `ActorContext`).

use async_trait::async_trait;
use tracing::{debug, trace};

use plexspaces_actor::actor_context::ProcessGroupService;
use plexspaces_actor::process_groups::ProcessGroupError;
use plexspaces_actor::{DiscoverOptions, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
use plexspaces_service_traits::PublishOutcome;

use super::state::{LocalGroupState, LocalMembership, ProcessGroupServiceImpl};

impl plexspaces_actor::Service for ProcessGroupServiceImpl {
    fn service_name(&self) -> String {
        use plexspaces_common::ServiceNameExt;
        plexspaces_actor::ServiceName::ServiceNameProcessGroupService
            .as_str()
            .to_string()
    }
}

/// Actor ids of the memberships of one group among `registrations`, deduplicated (the same
/// actor can be registered from several nodes) and sorted.
fn member_ids_of_group(registrations: Vec<ObjectRegistration>, prefix: &str) -> Vec<String> {
    let members: Vec<String> = registrations
        .into_iter()
        .filter(|r| r.object_id.starts_with(prefix))
        .map(|r| {
            // Extract actor_id from object_id: "pg:tenant:ns:group:member:actor@node". Only the
            // registering node is dropped: a canonical actor id carries its own `@node`, which
            // delivery needs.
            r.object_id
                .strip_prefix(prefix)
                .and_then(|s| s.rsplit_once('@').map(|(actor, _)| actor))
                .unwrap_or("")
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect();

    // Deduplicate (same actor might be registered from multiple nodes)
    let mut unique_members: Vec<String> = members
        .into_iter()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    unique_members.sort();
    unique_members
}

/// Members a publish hands the message to at once.
const PUBLISH_FANOUT: usize = 32;

impl ProcessGroupServiceImpl {
    /// Hands `message` to every member through the actor registry (local mailbox, or the remote
    /// node over gRPC), under the publisher's own context so tenant and namespace isolation
    /// apply. A member that cannot be reached (unknown id, gone actor, refused mailbox) is
    /// counted as failed and does not stop the others.
    async fn deliver(
        &self,
        ctx: &RequestContext,
        recipients: Vec<String>,
        message: Message,
    ) -> PublishOutcome {
        use futures::StreamExt;
        let Some(registry) = self.service_locator.actor_registry().await else {
            return PublishOutcome {
                delivered: 0,
                failed: recipients.len() as u32,
            };
        };
        let results: Vec<bool> = futures::stream::iter(recipients)
            .map(|member| {
                let (registry, message) = (registry.clone(), message.clone());
                async move {
                    let Ok(target) = plexspaces_actor::ActorId::from_canonical(&member) else {
                        return false;
                    };
                    match registry.tell(ctx, &target, message).await {
                        Ok(()) => true,
                        Err(error) => {
                            debug!(%member, %error, "A group member did not receive the message");
                            false
                        }
                    }
                }
            })
            .buffer_unordered(PUBLISH_FANOUT)
            .collect()
            .await;
        let delivered = results.iter().filter(|ok| **ok).count() as u32;
        PublishOutcome {
            delivered,
            failed: results.len() as u32 - delivered,
        }
    }

    /// Registers `actor_id` in the local cache (or raises its join count) and merges `topics`;
    /// returns the new join count.
    async fn record_local_join(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: &[String],
    ) -> i32 {
        let cache_key = Self::cache_key(ctx.tenant_id(), ctx.namespace(), group_name);
        let mut state = self.local_state.write().await;
        let group_state = state.entry(cache_key.clone()).or_default();

        let membership = group_state
            .members
            .entry(actor_id.to_string())
            .or_insert_with(|| LocalMembership {
                _actor_id: actor_id.to_string(),
                join_count: 0,
                topics: vec![],
                _joined_at: chrono::Utc::now().timestamp(),
            });

        // Increment join count (Erlang pg2 semantics)
        membership.join_count += 1;

        // Merge topics
        for topic in topics {
            if !membership.topics.contains(topic) {
                membership.topics.push(topic.clone());
            }
        }

        membership.join_count
    }

    /// Lowers the local join count of `actor_id`; returns whether the last join went away, the
    /// remaining join count and the actor's topics.
    async fn record_local_leave(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(bool, i32, Vec<String>), Box<dyn std::error::Error + Send + Sync>> {
        let cache_key = Self::cache_key(ctx.tenant_id(), ctx.namespace(), group_name);
        let mut state = self.local_state.write().await;

        if let Some(group_state) = state.get_mut(&cache_key) {
            if let Some(membership) = group_state.members.get_mut(actor_id) {
                membership.join_count = membership.join_count.saturating_sub(1);

                if membership.join_count == 0 {
                    let topics = membership.topics.clone();
                    group_state.members.remove(actor_id);
                    Ok((true, 0, topics))
                } else {
                    Ok((false, membership.join_count, membership.topics.clone()))
                }
            } else {
                Err(ProcessGroupError::ActorNotInGroup {
                    group_name: group_name.to_string(),
                    actor_id: actor_id.into(),
                }
                .into())
            }
        } else {
            Err(ProcessGroupError::GroupNotFound(group_name.to_string()).into())
        }
    }

    /// `all_members` limited to those that receive `topic_filter`: local members subscribed to
    /// it (or to every topic) and remote members, whose topics cannot be checked here.
    async fn recipients_for_topic(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic_filter: &str,
        all_members: Vec<String>,
    ) -> Vec<String> {
        // Get memberships to check topics
        let cache_key = Self::cache_key(ctx.tenant_id(), ctx.namespace(), group_name);
        let state = self.local_state.read().await;

        if let Some(group_state) = state.get(&cache_key) {
            all_members
                .into_iter()
                .filter(|actor_id| {
                    if let Some(membership) = group_state.members.get(actor_id) {
                        // Include if subscribed to topic OR has no topic filter (receives all)
                        membership.topics.is_empty()
                            || membership.topics.contains(&topic_filter.to_string())
                    } else {
                        // Remote member - include by default (can't check topics locally)
                        true
                    }
                })
                .collect()
        } else {
            all_members
        }
    }
}

#[async_trait]
impl ProcessGroupService for ProcessGroupServiceImpl {
    #[tracing::instrument(level = "debug", name = "process_group.create", skip_all, fields(group_name = %group_name, tenant_id = %ctx.tenant_id()))]
    async fn create_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        trace!("Creating process group");

        let object_registry = self.get_object_registry().await?;

        // Check if group already exists
        let group_id = Self::group_object_id(ctx.tenant_id(), ctx.namespace(), group_name);
        if object_registry
            .lookup(ctx, &group_id, Some(ObjectType::ObjectTypeProcessGroup))
            .await?
            .is_some()
        {
            return Err(ProcessGroupError::GroupAlreadyExists(group_name.to_string()).into());
        }

        // Register group in ObjectRegistry
        let registration = self.create_group_registration(ctx, group_name);
        object_registry.register(ctx, registration).await?;

        // Initialize local state
        let cache_key = Self::cache_key(ctx.tenant_id(), ctx.namespace(), group_name);
        let mut state = self.local_state.write().await;
        state.insert(cache_key, LocalGroupState::default());
        drop(state);

        self.count_operation("plexspaces_process_groups_created_total", ctx)
            .await;
        debug!(%group_name, "Process group created");

        Ok(())
    }

    #[tracing::instrument(level = "debug", name = "process_group.delete", skip_all, fields(group_name = %group_name, tenant_id = %ctx.tenant_id()))]
    async fn delete_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        trace!("Deleting process group");

        let object_registry = self.get_object_registry().await?;

        // Memberships first: a group created again under the same name must start empty, and a
        // membership of a group that is gone is unreachable. Each one is unregistered under its
        // own object id (the id carries the registering node).
        let member_prefix = format!(
            "pg:{}:{}:{}:member:",
            ctx.tenant_id(),
            ctx.namespace(),
            group_name
        );
        let memberships = object_registry
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeProcessGroup),
                    object_category: Some("membership".to_string()),
                    limit: 10000,
                    ..Default::default()
                },
            )
            .await?;
        for membership in memberships
            .into_iter()
            .filter(|r| r.object_id.starts_with(&member_prefix))
        {
            object_registry
                .unregister(
                    ctx,
                    ObjectType::ObjectTypeProcessGroup,
                    &membership.object_id,
                )
                .await?;
        }

        // Unregister group from ObjectRegistry (idempotent)
        let group_id = Self::group_object_id(ctx.tenant_id(), ctx.namespace(), group_name);
        let _ = object_registry
            .unregister(ctx, ObjectType::ObjectTypeProcessGroup, &group_id)
            .await;

        // Remove from local state
        let cache_key = Self::cache_key(ctx.tenant_id(), ctx.namespace(), group_name);
        let mut state = self.local_state.write().await;
        state.remove(&cache_key);
        drop(state);

        self.count_operation("plexspaces_process_groups_deleted_total", ctx)
            .await;
        debug!(%group_name, "Process group deleted");

        Ok(())
    }

    #[tracing::instrument(level = "debug", name = "process_group.join", skip_all, fields(group_name = %group_name, actor_id = %actor_id, tenant_id = %ctx.tenant_id()))]
    async fn join_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: Vec<String>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        trace!("Joining process group");

        let object_registry = self.get_object_registry().await?;

        // Verify group exists
        let group_id = Self::group_object_id(ctx.tenant_id(), ctx.namespace(), group_name);
        if object_registry
            .lookup(ctx, &group_id, Some(ObjectType::ObjectTypeProcessGroup))
            .await?
            .is_none()
        {
            return Err(ProcessGroupError::GroupNotFound(group_name.to_string()).into());
        }

        // Update local state first (fast path)
        let join_count = self
            .record_local_join(ctx, group_name, actor_id, &topics)
            .await;

        // Sync to ObjectRegistry
        let registration =
            self.create_membership_registration(ctx, group_name, actor_id, &topics, join_count);
        object_registry.register(ctx, registration).await?;

        self.count_operation("plexspaces_process_groups_joins_total", ctx)
            .await;
        debug!(%actor_id, %group_name, "Actor joined group");

        Ok(())
    }

    #[tracing::instrument(level = "debug", name = "process_group.leave", skip_all, fields(group_name = %group_name, actor_id = %actor_id, tenant_id = %ctx.tenant_id()))]
    async fn leave_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        trace!("Leaving process group");

        let object_registry = self.get_object_registry().await?;

        // Update local state
        let (should_unregister, new_join_count, topics) =
            self.record_local_leave(ctx, group_name, actor_id).await?;

        // Sync to ObjectRegistry
        let membership_id = Self::membership_object_id(
            ctx.tenant_id(),
            ctx.namespace(),
            group_name,
            actor_id,
            &self.local_node_id,
        );

        if should_unregister {
            object_registry
                .unregister(ctx, ObjectType::ObjectTypeProcessGroup, &membership_id)
                .await?;
        } else {
            // Update with new join count
            let registration = self.create_membership_registration(
                ctx,
                group_name,
                actor_id,
                &topics,
                new_join_count,
            );
            object_registry.register(ctx, registration).await?;
        }

        self.count_operation("plexspaces_process_groups_leaves_total", ctx)
            .await;
        debug!(%actor_id, %group_name, "Actor left group");

        Ok(())
    }

    async fn get_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        let object_registry = self.get_object_registry().await?;

        // Verify group exists
        let group_id = Self::group_object_id(ctx.tenant_id(), ctx.namespace(), group_name);
        if object_registry
            .lookup(ctx, &group_id, Some(ObjectType::ObjectTypeProcessGroup))
            .await?
            .is_none()
        {
            return Err(ProcessGroupError::GroupNotFound(group_name.to_string()).into());
        }

        // Discover all memberships from ObjectRegistry
        // Filter by object_type=ProcessGroup and object_category=membership
        let registrations = object_registry
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeProcessGroup),
                    object_category: Some("membership".to_string()),
                    limit: 10000,
                    ..Default::default()
                },
            )
            .await?;

        // Extract actor IDs from membership registrations for this group
        let prefix = format!(
            "pg:{}:{}:{}:member:",
            ctx.tenant_id(),
            ctx.namespace(),
            group_name
        );

        Ok(member_ids_of_group(registrations, &prefix))
    }

    async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        // Fast path: query local cache only
        let cache_key = Self::cache_key(ctx.tenant_id(), ctx.namespace(), group_name);
        let state = self.local_state.read().await;

        if let Some(group_state) = state.get(&cache_key) {
            let members: Vec<String> = group_state.members.keys().cloned().collect();
            Ok(members)
        } else {
            // Group doesn't exist locally - might exist on other nodes
            // Return empty rather than error (consistent with Erlang pg2)
            Ok(vec![])
        }
    }

    async fn list_groups(
        &self,
        ctx: &RequestContext,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        let object_registry = self.get_object_registry().await?;

        // Discover all groups from ObjectRegistry
        let registrations = object_registry
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeProcessGroup),
                    object_category: Some("pubsub".to_string()),
                    limit: 10000,
                    ..Default::default()
                },
            )
            .await?;

        // Extract group names from object_ids
        let prefix = format!("pg:{}:{}:", ctx.tenant_id(), ctx.namespace());

        let groups: Vec<String> = registrations
            .into_iter()
            .filter(|r| r.object_id.starts_with(&prefix) && r.object_category == "pubsub")
            .map(|r| {
                // Extract group_name from object_id: "pg:tenant:ns:group_name"
                r.object_id.strip_prefix(&prefix).unwrap_or("").to_string()
            })
            .filter(|s| !s.is_empty())
            .collect();

        Ok(groups)
    }

    #[tracing::instrument(level = "debug", name = "process_group.publish", skip_all, fields(group_name = %group_name, topic = ?topic, tenant_id = %ctx.tenant_id()))]
    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
        message: Message,
    ) -> Result<PublishOutcome, Box<dyn std::error::Error + Send + Sync>> {
        self.check_accepting_requests()?;

        trace!("Publishing to process group");

        // Get all members (cluster-wide)
        let all_members = self.get_members(ctx, group_name).await?;

        // Filter by topic if specified
        let recipients = if let Some(topic_filter) = topic {
            self.recipients_for_topic(ctx, group_name, topic_filter, all_members)
                .await
        } else {
            all_members
        };

        let outcome = self.deliver(ctx, recipients, message).await;

        debug!(
            delivered = outcome.delivered,
            failed = outcome.failed,
            %group_name,
            "Published message to the members of a group"
        );

        self.count_operation("plexspaces_process_groups_publish_total", ctx)
            .await;
        metrics::histogram!("plexspaces_process_groups_fanout_size")
            .record(f64::from(outcome.delivered + outcome.failed));
        if outcome.failed > 0 {
            self.count_operation("plexspaces_process_groups_publish_failures_total", ctx)
                .await;
        }

        Ok(outcome)
    }
}
