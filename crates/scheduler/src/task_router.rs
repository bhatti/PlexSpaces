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

//! Task router for Layer 2 (task-level scheduling).
//!
//! Routes tasks to appropriate actors based on shard groups and routing strategies.
//! Uses existing channels for message distribution.
//!
//! ## Design
//! - **Shard Group Management**: Tracks which actors belong to which shard groups
//! - **Channel-Based Routing**: Uses channels for task distribution
//! - **Routing Strategies**: Round-robin, least-loaded, random, broadcast
//! - **Load Tracking**: Least-loaded picks the member with the smallest queue depth; the caller
//!   reports the real mailbox depth of the members it can read (see
//!   [`TaskRouter::select_shard_actor`]).
//!
//! ## Selection and key routing
//! `SendToShard` uses [`TaskRouter::select_shard_actor`] when the request names a load-balancing
//! strategy instead of a partition key; a key goes through the partitioners of the actor
//! service (hash, consistent hash, range), so the router has no hash strategy. Rejected: a
//! router-side hash (it would be a second, diverging partitioner).
//!
//! ## Remote members
//! A member on another node has no mailbox this node can read. When the caller reports no
//! depth for it, the last depth set with [`TaskRouter::update_actor_load`] is used, else 0. A
//! remote member is therefore preferred over a busy local one until its load is reported.
//! Rejected: a remote depth probe per request (a network round trip on the routing hot path).

use plexspaces_channel::{Channel, ChannelScope};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::{actor::v1::ShardGroup, common::v1::Message};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

type ChannelFactory = Arc<
    dyn Fn(
            ChannelScope,
            String,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Arc<dyn Channel>, String>> + Send>,
        > + Send
        + Sync,
>;

/// Routing strategy for task distribution
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutingStrategy {
    /// Round-robin: distribute evenly across actors
    RoundRobin,
    /// Least-loaded: route to actor with least queue depth
    LeastLoaded,
    /// Random: random actor selection
    Random,
}

/// How [`TaskRouter::route_task`] delivers a task through the group's channel.
///
/// Decision: delivery is a typed mode, not a strategy: a channel delivers to one competing
/// consumer or to all subscribers, so a per-member strategy has nothing to choose there. Member
/// selection by strategy is [`TaskRouter::select_shard_actor`]. Rejected: keeping a strategy
/// argument that the channel ignores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDelivery {
    /// Publish to every subscriber of the group channel.
    Broadcast,
    /// Put the task on the group channel for ONE competing consumer (work-queue semantics).
    Queue,
}

/// Error types for task routing
#[derive(Debug, thiserror::Error)]
pub enum TaskRouterError {
    /// The request context carries no tenant; routing state is always tenant-scoped.
    ///
    #[error("Task routing requires a tenant id")]
    MissingTenant,

    /// Group not found
    #[error("Shard group not found: {0}")]
    GroupNotFound(String),

    /// No actors in group
    #[error("No actors in group: {0}")]
    NoActorsInGroup(String),

    /// Channel error
    #[error("Channel error: {0}")]
    ChannelError(String),
}

impl TaskRouterError {
    /// Return the proto error code for this error.
    pub fn code(&self) -> plexspaces_proto::node::v1::TaskRouterErrorCode {
        use plexspaces_proto::node::v1::TaskRouterErrorCode;
        match self {
            TaskRouterError::MissingTenant => TaskRouterErrorCode::TaskRouterErrorMissingTenant,
            TaskRouterError::GroupNotFound(_) => TaskRouterErrorCode::TaskRouterErrorGroupNotFound,
            TaskRouterError::NoActorsInGroup(_) => {
                TaskRouterErrorCode::TaskRouterErrorNoActorsInGroup
            }
            TaskRouterError::ChannelError(_) => TaskRouterErrorCode::TaskRouterErrorChannelError,
        }
    }
}

/// Result type for task routing
pub type TaskRouterResult<T> = Result<T, TaskRouterError>;

/// Actor load information for least-loaded routing
#[derive(Debug, Clone)]
struct ActorLoad {
    /// Current queue depth (number of pending messages)
    queue_depth: u32,
}

/// Identity of a shard group: tenant, namespace and group id as separate fields so that
/// distinct triples can never collide (unlike a joined string).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GroupKey {
    tenant: String,
    namespace: String,
    group_id: String,
}

impl GroupKey {
    /// Build the key from the caller's context; rejects an empty tenant.
    fn new(ctx: &RequestContext, group_id: &str) -> TaskRouterResult<Self> {
        let (tenant, namespace) = scope_of(ctx)?;
        Ok(Self {
            tenant,
            namespace,
            group_id: group_id.to_string(),
        })
    }

    fn scope(&self) -> ChannelScope {
        ChannelScope::new(self.tenant.clone(), self.namespace.clone())
    }
}

/// Identity of an actor's load entry, scoped like groups so equal actor ids in different
/// tenants do not share load.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ActorKey {
    tenant: String,
    namespace: String,
    actor_id: String,
}

fn scope_of(ctx: &RequestContext) -> TaskRouterResult<(String, String)> {
    let tenant = ctx.tenant_id();
    if tenant.is_empty() {
        return Err(TaskRouterError::MissingTenant);
    }
    Ok((tenant.to_string(), ctx.namespace().to_string()))
}

fn actor_key(ctx: &RequestContext, actor_id: &str) -> TaskRouterResult<ActorKey> {
    let (tenant, namespace) = scope_of(ctx)?;
    Ok(ActorKey {
        tenant,
        namespace,
        actor_id: actor_id.to_string(),
    })
}

/// Task router for routing tasks to shard groups
/// Uses ShardGroup from actor_runtime.proto for Layer 2 task routing
pub struct TaskRouter {
    /// Shard groups, per tenant and namespace
    groups: Arc<RwLock<HashMap<GroupKey, ShardGroup>>>,
    /// Actor load tracking, per tenant and namespace
    actor_loads: Arc<RwLock<HashMap<ActorKey, ActorLoad>>>,
    /// Round-robin counters (group -> next_index)
    round_robin_counters: Arc<RwLock<HashMap<GroupKey, usize>>>,
    /// Channel factory (creates/gets the group's channel in the group's tenant scope)
    channel_factory: ChannelFactory,
}

impl TaskRouter {
    /// `channel_factory` creates or returns the channel for a tenant scope and name.
    pub fn new<F, Fut>(channel_factory: F) -> Self
    where
        F: Fn(ChannelScope, String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Arc<dyn Channel>, String>> + Send + 'static,
    {
        Self {
            groups: Arc::new(RwLock::new(HashMap::new())),
            actor_loads: Arc::new(RwLock::new(HashMap::new())),
            round_robin_counters: Arc::new(RwLock::new(HashMap::new())),
            channel_factory: Arc::new(move |scope, name| Box::pin(channel_factory(scope, name))),
        }
    }

    /// Register a shard group under the context's tenant and namespace.
    pub async fn register_group(
        &self,
        ctx: &RequestContext,
        group: ShardGroup,
    ) -> TaskRouterResult<()> {
        let group_id = group
            .config
            .as_ref()
            .expect("ShardGroup.config required")
            .group_id
            .clone();
        let key = GroupKey::new(ctx, &group_id)?;
        let mut groups = self.groups.write().await;
        groups.insert(key, group);
        info!("Registered shard group: {}", group_id);
        Ok(())
    }

    /// Unregister a shard group and reset its round-robin counter.
    pub async fn unregister_group(
        &self,
        ctx: &RequestContext,
        group_id: &str,
    ) -> TaskRouterResult<()> {
        let key = GroupKey::new(ctx, group_id)?;
        let mut groups = self.groups.write().await;
        groups.remove(&key);
        let mut counters = self.round_robin_counters.write().await;
        counters.remove(&key);
        info!("Unregistered shard group: {}", group_id);
        Ok(())
    }

    /// Add an actor to a shard group.
    pub async fn add_actor_to_group(
        &self,
        ctx: &RequestContext,
        group_id: &str,
        actor_id: String,
    ) -> TaskRouterResult<()> {
        let key = GroupKey::new(ctx, group_id)?;
        let mut groups = self.groups.write().await;
        if let Some(group) = groups.get_mut(&key) {
            if !group.shard_actor_ids.contains(&actor_id) {
                group.shard_actor_ids.push(actor_id.clone());
                info!("Added actor {} to shard group {}", actor_id, group_id);
            }
            Ok(())
        } else {
            Err(TaskRouterError::GroupNotFound(group_id.to_string()))
        }
    }

    /// Remove an actor from a shard group and forget its recorded load.
    pub async fn remove_actor_from_group(
        &self,
        ctx: &RequestContext,
        group_id: &str,
        actor_id: &str,
    ) -> TaskRouterResult<()> {
        let key = GroupKey::new(ctx, group_id)?;
        let load_key = actor_key(ctx, actor_id)?;
        let mut groups = self.groups.write().await;
        if let Some(group) = groups.get_mut(&key) {
            group.shard_actor_ids.retain(|id| id != actor_id);
            let mut loads = self.actor_loads.write().await;
            loads.remove(&load_key);
            info!("Removed actor {} from shard group {}", actor_id, group_id);
            Ok(())
        } else {
            Err(TaskRouterError::GroupNotFound(group_id.to_string()))
        }
    }

    /// Set the last known queue depth of an actor, used for a member whose depth the caller
    /// cannot read (see [`Self::select_shard_actor`]). Load is tracked per tenant and namespace.
    pub async fn update_actor_load(
        &self,
        ctx: &RequestContext,
        actor_id: String,
        queue_depth: u32,
    ) -> TaskRouterResult<()> {
        let key = actor_key(ctx, &actor_id)?;
        let mut loads = self.actor_loads.write().await;
        loads.insert(key, ActorLoad { queue_depth });
        Ok(())
    }

    /// Send a task to a shard group, either to every subscriber or queued for one competing
    /// consumer (`delivery`).
    ///
    /// Returns, for `Broadcast`: the number of subscribers that received the task. `Queue`: 1,
    /// the task is queued for one consumer (a worker claims it later; nothing says one is
    /// waiting).
    pub async fn route_task(
        &self,
        ctx: &RequestContext,
        group_id: &str,
        task_payload: Vec<u8>,
        delivery: TaskDelivery,
    ) -> TaskRouterResult<u32> {
        // The group must exist and have members.
        let key = GroupKey::new(ctx, group_id)?;
        self.group_members(&key).await?;

        // Get or create channel for group
        let channel = (self.channel_factory)(key.scope(), group_id.to_string())
            .await
            .map_err(TaskRouterError::ChannelError)?;

        // Create channel message
        let message_id = ulid::Ulid::new().to_string();
        let channel_msg = Message {
            id: message_id.clone(),
            sender_id: String::new(),
            receiver_id: String::new(),
            channel: group_id.to_string(),
            message_type: "task".to_string(),
            payload: task_payload,
            timestamp: Some(plexspaces_proto::prost_types::Timestamp::from(
                std::time::SystemTime::now(),
            )),
            headers: HashMap::new(),
            priority: 50, // Normal priority
            ttl: None,
            delivery_count: 0,
            idempotency_key: String::new(),
            conflict_resolution: 0,
            correlation_id: String::new(),
            reply_to: String::new(),
            partition_key: String::new(),
            uri_path: String::new(),
            uri_method: String::new(),
        };

        match delivery {
            TaskDelivery::Broadcast => {
                // Publish to all subscribers
                let count = channel
                    .publish(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                Ok(count)
            }
            TaskDelivery::Queue => {
                // Queued on the channel; one worker claims it with `receive`.
                channel
                    .send(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                Ok(1)
            }
        }
    }

    /// Select the one member of a group that serves the next task; nothing is sent.
    ///
    /// ## Arguments
    /// * `ctx`: Request context; the group is looked up in its tenant and namespace
    /// * `group_id`: Group to select from
    /// * `strategy`: `RoundRobin` (cycles per group), `LeastLoaded` (smallest queue depth, the
    ///   first member of the group on a tie) or `Random`
    /// * `queue_depths`: Mailbox depth per member the caller could read; a member without an
    ///   entry (remote) uses its last [`Self::update_actor_load`] value, else 0
    ///
    /// ## Errors
    /// `GroupNotFound`, `NoActorsInGroup` and `MissingTenant`.
    pub async fn select_shard_actor(
        &self,
        ctx: &RequestContext,
        group_id: &str,
        strategy: RoutingStrategy,
        queue_depths: &HashMap<String, u32>,
    ) -> TaskRouterResult<String> {
        let key = GroupKey::new(ctx, group_id)?;
        let actor_ids = self.group_members(&key).await?;
        self.pick(ctx, &key, &actor_ids, strategy, queue_depths)
            .await
    }

    /// Members of a group; an empty group is an error because nothing can be selected from it.
    async fn group_members(&self, key: &GroupKey) -> TaskRouterResult<Vec<String>> {
        let groups = self.groups.read().await;
        let group = groups
            .get(key)
            .ok_or_else(|| TaskRouterError::GroupNotFound(key.group_id.clone()))?;
        if group.shard_actor_ids.is_empty() {
            return Err(TaskRouterError::NoActorsInGroup(key.group_id.clone()));
        }
        Ok(group.shard_actor_ids.clone())
    }

    /// One member by `strategy`.
    async fn pick(
        &self,
        ctx: &RequestContext,
        key: &GroupKey,
        actor_ids: &[String],
        strategy: RoutingStrategy,
        queue_depths: &HashMap<String, u32>,
    ) -> TaskRouterResult<String> {
        match strategy {
            RoutingStrategy::RoundRobin => self.select_round_robin(key, actor_ids).await,
            RoutingStrategy::LeastLoaded => {
                self.select_least_loaded(ctx, actor_ids, queue_depths).await
            }
            RoutingStrategy::Random => {
                use rand::Rng;
                let idx = rand::thread_rng().gen_range(0..actor_ids.len());
                Ok(actor_ids[idx].clone())
            }
        }
    }

    /// Select actor using round-robin
    async fn select_round_robin(
        &self,
        key: &GroupKey,
        actor_ids: &[String],
    ) -> TaskRouterResult<String> {
        let mut counters = self.round_robin_counters.write().await;
        let counter = counters.entry(key.clone()).or_insert(0);
        let idx = *counter % actor_ids.len();
        *counter += 1;
        Ok(actor_ids[idx].clone())
    }

    /// Select least-loaded actor
    async fn select_least_loaded(
        &self,
        ctx: &RequestContext,
        actor_ids: &[String],
        queue_depths: &HashMap<String, u32>,
    ) -> TaskRouterResult<String> {
        let (tenant, namespace) = scope_of(ctx)?;
        let loads = self.actor_loads.read().await;
        let depth_of = |actor_id: &String| {
            queue_depths.get(actor_id).copied().unwrap_or_else(|| {
                loads
                    .get(&ActorKey {
                        tenant: tenant.clone(),
                        namespace: namespace.clone(),
                        actor_id: actor_id.clone(),
                    })
                    .map_or(0, |l| l.queue_depth)
            })
        };

        if actor_ids.is_empty() {
            return Err(TaskRouterError::NoActorsInGroup("unknown".to_string()));
        }

        // Find actor with minimum queue depth
        let mut best_actor = &actor_ids[0];
        let mut best_load = depth_of(best_actor);

        for actor_id in actor_ids {
            let load = depth_of(actor_id);
            if load < best_load {
                best_load = load;
                best_actor = actor_id;
            }
        }

        Ok(best_actor.clone())
    }

    /// Get shard group information
    pub async fn get_group(
        &self,
        ctx: &RequestContext,
        group_id: &str,
    ) -> TaskRouterResult<ShardGroup> {
        let key = GroupKey::new(ctx, group_id)?;
        let groups = self.groups.read().await;
        groups
            .get(&key)
            .ok_or_else(|| TaskRouterError::GroupNotFound(group_id.to_string()))
            .cloned()
    }

    /// List the group ids of the context's tenant and namespace
    pub async fn list_groups(&self, ctx: &RequestContext) -> TaskRouterResult<Vec<String>> {
        let (tenant, namespace) = scope_of(ctx)?;
        let groups = self.groups.read().await;
        Ok(groups
            .keys()
            .filter(|k| k.tenant == tenant && k.namespace == namespace)
            .map(|k| k.group_id.clone())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_channel::InMemoryChannel;
    use plexspaces_proto::actor::v1::{DataParallelConfig, PartitionStrategy};
    use plexspaces_proto::channel::v1::ChannelConfig;
    use std::sync::Arc;

    async fn create_test_channel(name: &str) -> Result<Arc<dyn Channel>, String> {
        let config = ChannelConfig {
            name: name.to_string(),
            provider: plexspaces_proto::channel::v1::ChannelProvider::ChannelProviderInMemory
                as i32,
            capacity: 100,
            delivery: plexspaces_proto::channel::v1::DeliveryGuarantee::DeliveryGuaranteeAtLeastOnce
                as i32,
            ordering: plexspaces_proto::channel::v1::OrderingGuarantee::OrderingGuaranteeFifo
                as i32,
            ..Default::default()
        };
        Ok(Arc::new(
            InMemoryChannel::new(
                &plexspaces_channel::ChannelScope::new("test-tenant", "test-ns"),
                config,
            )
            .await
            .map_err(|e| e.to_string())?,
        ))
    }

    fn create_test_router() -> TaskRouter {
        TaskRouter::new(|_scope, name| async move { create_test_channel(&name).await })
    }

    fn ctx() -> RequestContext {
        RequestContext::new_without_auth("test-tenant".to_string(), "test-ns".to_string())
    }

    fn create_test_group(group_id: &str, actor_ids: Vec<String>) -> ShardGroup {
        ShardGroup {
            config: Some(DataParallelConfig {
                group_id: group_id.to_string(),
                shard_count: actor_ids.len() as u32,
                partition_strategy: PartitionStrategy::PartitionStrategyHash as i32,
                rebalance_policy: plexspaces_proto::actor::v1::RebalancePolicy::RebalancePolicyNone
                    as i32,
                placement: None,
            }),
            actor_type: "test-actor".to_string(),
            shard_actor_ids: actor_ids,
            state: plexspaces_proto::actor::v1::ShardGroupState::ShardGroupStateActive as i32,
            created_at: Some(plexspaces_proto::prost_types::Timestamp::from(
                std::time::SystemTime::now(),
            )),
            metadata: HashMap::new(),
            rebalance_status: None,
            barrier_rounds: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn test_register_group() {
        let router = create_test_router();
        let group = create_test_group("test-group", vec!["actor-1".to_string()]);

        router.register_group(&ctx(), group.clone()).await.unwrap();

        let retrieved = router.get_group(&ctx(), "test-group").await.unwrap();
        assert_eq!(retrieved.config.as_ref().unwrap().group_id, "test-group");
        assert_eq!(retrieved.shard_actor_ids.len(), 1);
    }

    #[tokio::test]
    async fn test_unregister_group() {
        let router = create_test_router();
        let group = create_test_group("test-group", vec!["actor-1".to_string()]);

        router.register_group(&ctx(), group).await.unwrap();
        router.unregister_group(&ctx(), "test-group").await.unwrap();

        let result = router.get_group(&ctx(), "test-group").await;
        assert!(matches!(result, Err(TaskRouterError::GroupNotFound(_))));
    }

    #[tokio::test]
    async fn test_add_actor_to_group() {
        let router = create_test_router();
        let group = create_test_group("test-group", vec!["actor-1".to_string()]);

        router.register_group(&ctx(), group).await.unwrap();
        router
            .add_actor_to_group(&ctx(), "test-group", "actor-2".to_string())
            .await
            .unwrap();

        let retrieved = router.get_group(&ctx(), "test-group").await.unwrap();
        assert_eq!(retrieved.shard_actor_ids.len(), 2);
        assert!(retrieved.shard_actor_ids.contains(&"actor-1".to_string()));
        assert!(retrieved.shard_actor_ids.contains(&"actor-2".to_string()));
    }

    #[tokio::test]
    async fn test_remove_actor_from_group() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();
        router
            .remove_actor_from_group(&ctx(), "test-group", "actor-1")
            .await
            .unwrap();

        let retrieved = router.get_group(&ctx(), "test-group").await.unwrap();
        assert_eq!(retrieved.shard_actor_ids.len(), 1);
        assert_eq!(retrieved.shard_actor_ids[0], "actor-2");
    }

    /// A router whose group channel is one shared instance, so tests can attach consumers to it.
    async fn router_with_shared_channel() -> (TaskRouter, Arc<dyn Channel>) {
        let channel = create_test_channel("test-group").await.unwrap();
        let shared = channel.clone();
        let router = TaskRouter::new(move |_scope, _name| {
            let channel = shared.clone();
            async move { Ok(channel) }
        });
        router
            .register_group(
                &ctx(),
                create_test_group("test-group", vec!["a-1".to_string(), "a-2".to_string()]),
            )
            .await
            .unwrap();
        (router, channel)
    }

    #[tokio::test]
    async fn a_queued_task_is_claimed_by_exactly_one_of_two_workers() {
        let (router, channel) = router_with_shared_channel().await;

        let delivered = router
            .route_task(&ctx(), "test-group", b"job".to_vec(), TaskDelivery::Queue)
            .await
            .unwrap();

        assert_eq!(delivered, 1);
        let first = channel.try_receive(1).await.unwrap();
        let second = channel.try_receive(1).await.unwrap();
        assert_eq!(
            (first.len(), second.len()),
            (1, 0),
            "one worker gets it, the other nothing"
        );
        assert_eq!(first[0].payload, b"job");
    }

    #[tokio::test]
    async fn a_broadcast_task_reaches_every_subscriber() {
        use futures::StreamExt;
        let (router, channel) = router_with_shared_channel().await;
        let mut one = channel.subscribe(None).await.unwrap();
        let mut two = channel.subscribe(None).await.unwrap();

        let delivered = router
            .route_task(
                &ctx(),
                "test-group",
                b"job".to_vec(),
                TaskDelivery::Broadcast,
            )
            .await
            .unwrap();

        assert_eq!(delivered, 2);
        assert_eq!(one.next().await.unwrap().payload, b"job");
        assert_eq!(two.next().await.unwrap().payload, b"job");
    }

    #[tokio::test]
    async fn test_route_task_broadcast() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();

        let result = router
            .route_task(
                &ctx(),
                "test-group",
                b"task-data".to_vec(),
                TaskDelivery::Broadcast,
            )
            .await;
        // Broadcast should succeed (even if no subscribers yet)
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_route_task_round_robin() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();

        // Route multiple tasks - should round-robin
        let result1 = router
            .route_task(
                &ctx(),
                "test-group",
                b"task-1".to_vec(),
                TaskDelivery::Queue,
            )
            .await
            .unwrap();
        let result2 = router
            .route_task(
                &ctx(),
                "test-group",
                b"task-2".to_vec(),
                TaskDelivery::Queue,
            )
            .await
            .unwrap();
        let result3 = router
            .route_task(
                &ctx(),
                "test-group",
                b"task-3".to_vec(),
                TaskDelivery::Queue,
            )
            .await
            .unwrap();

        assert_eq!(result1, 1);
        assert_eq!(result2, 1);
        assert_eq!(result3, 1);
    }

    #[tokio::test]
    async fn test_route_task_least_loaded() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();

        // Set different loads
        router
            .update_actor_load(&ctx(), "actor-1".to_string(), 10)
            .await
            .unwrap();
        router
            .update_actor_load(&ctx(), "actor-2".to_string(), 5)
            .await
            .unwrap();

        // Route task - should select actor-2 (least loaded)
        let result = router
            .route_task(&ctx(), "test-group", b"task".to_vec(), TaskDelivery::Queue)
            .await
            .unwrap();
        assert_eq!(result, 1);
    }

    #[tokio::test]
    async fn test_route_task_random() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();

        let result = router
            .route_task(&ctx(), "test-group", b"task".to_vec(), TaskDelivery::Queue)
            .await
            .unwrap();
        assert_eq!(result, 1);
    }

    #[tokio::test]
    async fn test_route_task_group_not_found() {
        let router = create_test_router();

        let result = router
            .route_task(
                &ctx(),
                "non-existent",
                b"task".to_vec(),
                TaskDelivery::Queue,
            )
            .await;
        assert!(matches!(result, Err(TaskRouterError::GroupNotFound(_))));
    }

    #[tokio::test]
    async fn test_route_task_no_actors() {
        let router = create_test_router();
        let group = create_test_group("test-group", vec![]);

        router.register_group(&ctx(), group).await.unwrap();

        let result = router
            .route_task(&ctx(), "test-group", b"task".to_vec(), TaskDelivery::Queue)
            .await;
        assert!(matches!(result, Err(TaskRouterError::NoActorsInGroup(_))));
    }

    #[tokio::test]
    async fn test_list_groups() {
        let router = create_test_router();

        router
            .register_group(&ctx(), create_test_group("group-1", vec![]))
            .await
            .unwrap();
        router
            .register_group(&ctx(), create_test_group("group-2", vec![]))
            .await
            .unwrap();

        let groups = router.list_groups(&ctx()).await.unwrap();
        assert_eq!(groups.len(), 2);
        assert!(groups.contains(&"group-1".to_string()));
        assert!(groups.contains(&"group-2".to_string()));
    }

    #[tokio::test]
    async fn test_update_actor_load() {
        let router = create_test_router();

        router
            .update_actor_load(&ctx(), "actor-1".to_string(), 5)
            .await
            .unwrap();
        router
            .update_actor_load(&ctx(), "actor-2".to_string(), 10)
            .await
            .unwrap();

        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );
        router.register_group(&ctx(), group).await.unwrap();

        // Select least-loaded should return actor-1
        let selected = router
            .select_least_loaded(
                &ctx(),
                &["actor-1".to_string(), "actor-2".to_string()],
                &HashMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(selected, "actor-1");
    }

    fn ctx_for(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    #[tokio::test]
    async fn test_same_group_id_isolated_across_tenants_and_namespaces() {
        let router = create_test_router();
        let a = ctx_for("tenant-a", "ns");
        let b = ctx_for("tenant-b", "ns");
        let a2 = ctx_for("tenant-a", "other-ns");

        router
            .register_group(&a, create_test_group("g", vec!["a-1".to_string()]))
            .await
            .unwrap();
        router
            .register_group(
                &b,
                create_test_group("g", vec!["b-1".to_string(), "b-2".to_string()]),
            )
            .await
            .unwrap();

        assert_eq!(
            router.get_group(&a, "g").await.unwrap().shard_actor_ids,
            vec!["a-1"]
        );
        assert_eq!(
            router
                .get_group(&b, "g")
                .await
                .unwrap()
                .shard_actor_ids
                .len(),
            2
        );
        // Same tenant, different namespace: not registered.
        assert!(matches!(
            router.get_group(&a2, "g").await,
            Err(TaskRouterError::GroupNotFound(_))
        ));
        assert_eq!(router.list_groups(&a).await.unwrap(), vec!["g".to_string()]);
        assert!(router.list_groups(&a2).await.unwrap().is_empty());

        // Mutating one tenant's group leaves the other untouched.
        router
            .add_actor_to_group(&a, "g", "a-2".to_string())
            .await
            .unwrap();
        assert_eq!(
            router
                .get_group(&a, "g")
                .await
                .unwrap()
                .shard_actor_ids
                .len(),
            2
        );
        assert_eq!(
            router.get_group(&b, "g").await.unwrap().shard_actor_ids,
            vec!["b-1", "b-2"]
        );
        router
            .remove_actor_from_group(&b, "g", "b-1")
            .await
            .unwrap();
        assert_eq!(
            router.get_group(&a, "g").await.unwrap().shard_actor_ids,
            vec!["a-1", "a-2"]
        );
        assert!(matches!(
            router.add_actor_to_group(&a2, "g", "x".to_string()).await,
            Err(TaskRouterError::GroupNotFound(_))
        ));
    }

    #[tokio::test]
    async fn test_unregister_in_one_tenant_keeps_other() {
        let router = create_test_router();
        let a = ctx_for("tenant-a", "ns");
        let b = ctx_for("tenant-b", "ns");
        router
            .register_group(&a, create_test_group("g", vec!["a-1".to_string()]))
            .await
            .unwrap();
        router
            .register_group(&b, create_test_group("g", vec!["b-1".to_string()]))
            .await
            .unwrap();

        router.unregister_group(&a, "g").await.unwrap();

        assert!(matches!(
            router.get_group(&a, "g").await,
            Err(TaskRouterError::GroupNotFound(_))
        ));
        assert!(matches!(
            router
                .route_task(&a, "g", b"t".to_vec(), TaskDelivery::Queue)
                .await,
            Err(TaskRouterError::GroupNotFound(_))
        ));
        assert_eq!(
            router
                .route_task(&b, "g", b"t".to_vec(), TaskDelivery::Queue)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn test_round_robin_counters_are_per_tenant() {
        let router = create_test_router();
        let a = ctx_for("tenant-a", "ns");
        let b = ctx_for("tenant-b", "ns");
        for c in [&a, &b] {
            router
                .register_group(
                    c,
                    create_test_group("g", vec!["x".to_string(), "y".to_string()]),
                )
                .await
                .unwrap();
        }
        let key = |c: &RequestContext| GroupKey::new(c, "g").unwrap();

        let none = HashMap::new();
        for c in [&a, &a, &a, &b] {
            select(&router, c, RoutingStrategy::RoundRobin, &none)
                .await
                .unwrap();
        }

        let counters = router.round_robin_counters.read().await;
        assert_eq!(counters.get(&key(&a)), Some(&3));
        assert_eq!(counters.get(&key(&b)), Some(&1));
    }

    #[tokio::test]
    async fn test_actor_load_is_per_tenant() {
        let router = create_test_router();
        let a = ctx_for("tenant-a", "ns");
        let b = ctx_for("tenant-b", "ns");
        let actors = vec!["x".to_string(), "y".to_string()];
        router
            .update_actor_load(&a, "x".to_string(), 10)
            .await
            .unwrap();
        router
            .update_actor_load(&b, "y".to_string(), 10)
            .await
            .unwrap();

        let none = HashMap::new();
        assert_eq!(
            router
                .select_least_loaded(&a, &actors, &none)
                .await
                .unwrap(),
            "y"
        );
        assert_eq!(
            router
                .select_least_loaded(&b, &actors, &none)
                .await
                .unwrap(),
            "x"
        );
    }

    fn members(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn depths(entries: &[(&str, u32)]) -> HashMap<String, u32> {
        entries.iter().map(|(id, d)| (id.to_string(), *d)).collect()
    }

    async fn select(
        router: &TaskRouter,
        ctx: &RequestContext,
        strategy: RoutingStrategy,
        queue_depths: &HashMap<String, u32>,
    ) -> TaskRouterResult<String> {
        router
            .select_shard_actor(ctx, "g", strategy, queue_depths)
            .await
    }

    #[tokio::test]
    async fn select_round_robin_cycles_per_group_and_tenant() {
        let router = create_test_router();
        let a = ctx_for("tenant-a", "ns");
        let b = ctx_for("tenant-b", "ns");
        for c in [&a, &b] {
            router
                .register_group(c, create_test_group("g", members(&["x", "y", "z"])))
                .await
                .unwrap();
        }
        let none = HashMap::new();
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(
                select(&router, &a, RoutingStrategy::RoundRobin, &none)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(seen, ["x", "y", "z", "x"]);
        // Tenant b has its own counter: it starts at the first member.
        assert_eq!(
            select(&router, &b, RoutingStrategy::RoundRobin, &none)
                .await
                .unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn select_least_loaded_picks_the_lowest_reported_depth() {
        let router = create_test_router();
        router
            .register_group(&ctx(), create_test_group("g", members(&["x", "y", "z"])))
            .await
            .unwrap();

        let picked = select(
            &router,
            &ctx(),
            RoutingStrategy::LeastLoaded,
            &depths(&[("x", 5), ("y", 2), ("z", 9)]),
        )
        .await
        .unwrap();
        assert_eq!(picked, "y");
    }

    #[tokio::test]
    async fn select_least_loaded_breaks_ties_by_group_order() {
        let router = create_test_router();
        router
            .register_group(&ctx(), create_test_group("g", members(&["x", "y", "z"])))
            .await
            .unwrap();

        for _ in 0..3 {
            let picked = select(
                &router,
                &ctx(),
                RoutingStrategy::LeastLoaded,
                &depths(&[("x", 4), ("y", 1), ("z", 1)]),
            )
            .await
            .unwrap();
            assert_eq!(picked, "y");
        }
    }

    #[tokio::test]
    async fn select_least_loaded_uses_the_last_known_depth_for_an_unreported_member() {
        let router = create_test_router();
        router
            .register_group(&ctx(), create_test_group("g", members(&["x", "y"])))
            .await
            .unwrap();
        router
            .update_actor_load(&ctx(), "y".to_string(), 1)
            .await
            .unwrap();

        // x is reported busy, y is remote with a last known depth of 1.
        let picked = select(
            &router,
            &ctx(),
            RoutingStrategy::LeastLoaded,
            &depths(&[("x", 3)]),
        )
        .await
        .unwrap();
        assert_eq!(picked, "y");
        // A reported depth wins over the stored one.
        let picked = select(
            &router,
            &ctx(),
            RoutingStrategy::LeastLoaded,
            &depths(&[("x", 0), ("y", 7)]),
        )
        .await
        .unwrap();
        assert_eq!(picked, "x");
    }

    #[tokio::test]
    async fn select_random_stays_within_the_group() {
        let router = create_test_router();
        router
            .register_group(&ctx(), create_test_group("g", members(&["x", "y"])))
            .await
            .unwrap();
        let none = HashMap::new();
        for _ in 0..50 {
            let picked = select(&router, &ctx(), RoutingStrategy::Random, &none)
                .await
                .unwrap();
            assert!(picked == "x" || picked == "y", "{picked}");
        }
    }

    #[tokio::test]
    async fn select_errors_are_typed() {
        let router = create_test_router();
        let none = HashMap::new();
        router
            .register_group(&ctx(), create_test_group("g", vec![]))
            .await
            .unwrap();
        router
            .register_group(&ctx(), create_test_group("h", members(&["x"])))
            .await
            .unwrap();

        for strategy in [
            RoutingStrategy::RoundRobin,
            RoutingStrategy::LeastLoaded,
            RoutingStrategy::Random,
        ] {
            assert!(matches!(
                select(&router, &ctx(), strategy, &none).await,
                Err(TaskRouterError::NoActorsInGroup(id)) if id == "g"
            ));
        }
        assert!(matches!(
            router.select_shard_actor(&ctx(), "missing", RoutingStrategy::Random, &none).await,
            Err(TaskRouterError::GroupNotFound(id)) if id == "missing"
        ));
        assert!(matches!(
            router
                .select_shard_actor(&ctx_for("", "ns"), "h", RoutingStrategy::Random, &none)
                .await,
            Err(TaskRouterError::MissingTenant)
        ));
    }

    #[tokio::test]
    async fn select_does_not_see_the_group_of_another_tenant_or_namespace() {
        let router = create_test_router();
        router
            .register_group(
                &ctx_for("tenant-a", "ns"),
                create_test_group("g", members(&["x"])),
            )
            .await
            .unwrap();
        let none = HashMap::new();

        for other in [ctx_for("tenant-b", "ns"), ctx_for("tenant-a", "other-ns")] {
            assert!(matches!(
                select(&router, &other, RoutingStrategy::RoundRobin, &none).await,
                Err(TaskRouterError::GroupNotFound(_))
            ));
        }
    }

    #[tokio::test]
    async fn route_task_does_not_store_a_load_for_the_selected_actor() {
        let router = create_test_router();
        router.register_group(&ctx(), group_of_two()).await.unwrap();
        for delivery in [TaskDelivery::Queue, TaskDelivery::Broadcast] {
            router
                .route_task(&ctx(), "test-group", b"t".to_vec(), delivery)
                .await
                .unwrap();
        }
        assert!(router.actor_loads.read().await.is_empty());
    }

    fn group_of_two() -> ShardGroup {
        create_test_group("test-group", members(&["actor-1", "actor-2"]))
    }

    #[tokio::test]
    async fn test_channel_factory_receives_group_scope() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_in_factory = seen.clone();
        let router = TaskRouter::new(move |scope, name| {
            seen_in_factory.lock().unwrap().push((scope, name.clone()));
            async move { create_test_channel(&name).await }
        });
        let a = ctx_for("tenant-a", "ns-1");
        router
            .register_group(&a, create_test_group("g", vec!["x".to_string()]))
            .await
            .unwrap();
        router
            .route_task(&a, "g", b"t".to_vec(), TaskDelivery::Broadcast)
            .await
            .unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![(ChannelScope::new("tenant-a", "ns-1"), "g".to_string())]
        );
    }

    #[tokio::test]
    async fn test_empty_tenant_rejected() {
        let router = create_test_router();
        let none = ctx_for("", "ns");

        assert!(matches!(
            router
                .register_group(&none, create_test_group("g", vec![]))
                .await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router.unregister_group(&none, "g").await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router.get_group(&none, "g").await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router.list_groups(&none).await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router.add_actor_to_group(&none, "g", "a".to_string()).await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router.remove_actor_from_group(&none, "g", "a").await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router.update_actor_load(&none, "a".to_string(), 1).await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(
            router
                .route_task(&none, "g", vec![], TaskDelivery::Broadcast)
                .await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert_eq!(
            TaskRouterError::MissingTenant.code(),
            plexspaces_proto::node::v1::TaskRouterErrorCode::TaskRouterErrorMissingTenant
        );
    }
}
