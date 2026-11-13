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
//! ## Purpose
//! Routes tasks to appropriate actors based on shard groups and routing strategies.
//! Uses existing channels for message distribution.
//!
//! ## Design
//! - **Shard Group Management**: Tracks which actors belong to which shard groups
//! - **Channel-Based Routing**: Uses channels for task distribution
//! - **Routing Strategies**: Round-robin, least-loaded, random, hash, broadcast
//! - **Load Tracking**: Monitors actor queue depth for least-loaded routing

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
    /// Hash: consistent hashing (for sharding)
    Hash,
    /// Broadcast: send to all actors in group
    Broadcast,
}

/// Error types for task routing
#[derive(Debug, thiserror::Error)]
pub enum TaskRouterError {
    /// The request context carries no tenant; routing state is always tenant-scoped.
    ///
    /// Rust-only: the proto `TaskRouterErrorCode` has no value for it, so `code()` returns `None`.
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

    /// Invalid routing strategy
    #[error("Invalid routing strategy")]
    InvalidStrategy,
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
            TaskRouterError::InvalidStrategy => TaskRouterErrorCode::TaskRouterErrorInvalidStrategy,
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
    /// Create a new task router
    ///
    /// ## Arguments
    /// * `channel_factory`: Function to create/get a channel by tenant scope and name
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

    /// Register a shard group
    ///
    /// ## Arguments
    /// * `ctx`: Request context; the group is registered under its tenant and namespace
    /// * `group`: Shard group to register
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

    /// Unregister a shard group
    ///
    /// ## Arguments
    /// * `ctx`: Request context
    /// * `group_id`: ID of group to unregister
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

    /// Add actor to shard group
    ///
    /// ## Arguments
    /// * `ctx`: Request context
    /// * `group_id`: Group to add actor to
    /// * `actor_id`: Actor ID to add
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

    /// Remove actor from shard group
    ///
    /// ## Arguments
    /// * `ctx`: Request context
    /// * `group_id`: Group to remove actor from
    /// * `actor_id`: Actor ID to remove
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

    /// Update actor load (queue depth)
    ///
    /// ## Arguments
    /// * `ctx`: Request context; load is tracked per tenant and namespace
    /// * `actor_id`: Actor ID
    /// * `queue_depth`: Current queue depth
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

    /// Route task to shard group
    ///
    /// ## Arguments
    /// * `ctx`: Request context
    /// * `group_id`: Group to route to
    /// * `task_payload`: Task payload
    /// * `strategy`: Routing strategy
    ///
    /// ## Returns
    /// Number of actors that received the task
    pub async fn route_task(
        &self,
        ctx: &RequestContext,
        group_id: &str,
        task_payload: Vec<u8>,
        strategy: RoutingStrategy,
    ) -> TaskRouterResult<u32> {
        // Get group and actor IDs
        let key = GroupKey::new(ctx, group_id)?;
        let actor_ids = {
            let groups = self.groups.read().await;
            let group = groups
                .get(&key)
                .ok_or_else(|| TaskRouterError::GroupNotFound(group_id.to_string()))?;
            if group.shard_actor_ids.is_empty() {
                return Err(TaskRouterError::NoActorsInGroup(group_id.to_string()));
            }
            group.shard_actor_ids.clone()
        };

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

        // Route based on strategy
        match strategy {
            RoutingStrategy::Broadcast => {
                // Publish to all subscribers
                let count = channel
                    .publish(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                Ok(count)
            }
            RoutingStrategy::RoundRobin => {
                // Select actor using round-robin, then send to channel
                // Channel will deliver to that actor's subscription
                let actor_id = self.select_round_robin(&key, &actor_ids).await?;
                channel
                    .send(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                // Update load (message sent, queue depth increases)
                self.update_actor_load(ctx, actor_id, 0).await?; // TODO: Get actual queue depth
                Ok(1)
            }
            RoutingStrategy::LeastLoaded => {
                // Select least-loaded actor
                let actor_id = self.select_least_loaded(ctx, &actor_ids).await?;
                channel
                    .send(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                // Update load
                self.update_actor_load(ctx, actor_id, 0).await?; // TODO: Get actual queue depth
                Ok(1)
            }
            RoutingStrategy::Random => {
                // Select random actor
                use rand::Rng;
                let mut rng = rand::thread_rng();
                let idx = rng.gen_range(0..actor_ids.len());
                let actor_id = actor_ids[idx].clone();
                channel
                    .send(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                self.update_actor_load(ctx, actor_id, 0).await?;
                Ok(1)
            }
            RoutingStrategy::Hash => {
                // Use consistent hashing (simple hash for now)
                // TODO: Implement proper consistent hashing
                let hash = self.hash_key(&message_id);
                let idx = hash % actor_ids.len() as u64;
                let actor_id = actor_ids[idx as usize].clone();
                channel
                    .send(channel_msg)
                    .await
                    .map_err(|e| TaskRouterError::ChannelError(e.to_string()))?;
                self.update_actor_load(ctx, actor_id, 0).await?;
                Ok(1)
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
    ) -> TaskRouterResult<String> {
        let (tenant, namespace) = scope_of(ctx)?;
        let loads = self.actor_loads.read().await;
        let depth_of = |actor_id: &String| {
            loads
                .get(&ActorKey {
                    tenant: tenant.clone(),
                    namespace: namespace.clone(),
                    actor_id: actor_id.clone(),
                })
                .map(|l| l.queue_depth)
                .unwrap_or(0)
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

    /// Hash key for consistent hashing
    fn hash_key(&self, key: &str) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish()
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
            InMemoryChannel::new(&plexspaces_channel::ChannelScope::new("test-tenant", "test-ns"), config)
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

    #[tokio::test]
    async fn test_route_task_broadcast() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();

        let result = router
            .route_task(&ctx(), "test-group",
                b"task-data".to_vec(),
                RoutingStrategy::Broadcast,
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
            .route_task(&ctx(), "test-group",
                b"task-1".to_vec(),
                RoutingStrategy::RoundRobin,
            )
            .await
            .unwrap();
        let result2 = router
            .route_task(&ctx(), "test-group",
                b"task-2".to_vec(),
                RoutingStrategy::RoundRobin,
            )
            .await
            .unwrap();
        let result3 = router
            .route_task(&ctx(), "test-group",
                b"task-3".to_vec(),
                RoutingStrategy::RoundRobin,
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
        router.update_actor_load(&ctx(), "actor-1".to_string(), 10).await.unwrap();
        router.update_actor_load(&ctx(), "actor-2".to_string(), 5).await.unwrap();

        // Route task - should select actor-2 (least loaded)
        let result = router
            .route_task(&ctx(), "test-group", b"task".to_vec(), RoutingStrategy::LeastLoaded)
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
            .route_task(&ctx(), "test-group", b"task".to_vec(), RoutingStrategy::Random)
            .await
            .unwrap();
        assert_eq!(result, 1);
    }

    #[tokio::test]
    async fn test_route_task_hash() {
        let router = create_test_router();
        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );

        router.register_group(&ctx(), group).await.unwrap();

        let result = router
            .route_task(&ctx(), "test-group", b"task".to_vec(), RoutingStrategy::Hash)
            .await
            .unwrap();
        assert_eq!(result, 1);
    }

    #[tokio::test]
    async fn test_route_task_group_not_found() {
        let router = create_test_router();

        let result = router
            .route_task(&ctx(), "non-existent",
                b"task".to_vec(),
                RoutingStrategy::RoundRobin,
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
            .route_task(&ctx(), "test-group", b"task".to_vec(), RoutingStrategy::RoundRobin)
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

        router.update_actor_load(&ctx(), "actor-1".to_string(), 5).await.unwrap();
        router.update_actor_load(&ctx(), "actor-2".to_string(), 10).await.unwrap();

        let group = create_test_group(
            "test-group",
            vec!["actor-1".to_string(), "actor-2".to_string()],
        );
        router.register_group(&ctx(), group).await.unwrap();

        // Select least-loaded should return actor-1
        let selected = router
            .select_least_loaded(&ctx(), &["actor-1".to_string(), "actor-2".to_string()])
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
            .register_group(&b, create_test_group("g", vec!["b-1".to_string(), "b-2".to_string()]))
            .await
            .unwrap();

        assert_eq!(router.get_group(&a, "g").await.unwrap().shard_actor_ids, vec!["a-1"]);
        assert_eq!(router.get_group(&b, "g").await.unwrap().shard_actor_ids.len(), 2);
        // Same tenant, different namespace: not registered.
        assert!(matches!(
            router.get_group(&a2, "g").await,
            Err(TaskRouterError::GroupNotFound(_))
        ));
        assert_eq!(router.list_groups(&a).await.unwrap(), vec!["g".to_string()]);
        assert!(router.list_groups(&a2).await.unwrap().is_empty());

        // Mutating one tenant's group leaves the other untouched.
        router.add_actor_to_group(&a, "g", "a-2".to_string()).await.unwrap();
        assert_eq!(router.get_group(&a, "g").await.unwrap().shard_actor_ids.len(), 2);
        assert_eq!(router.get_group(&b, "g").await.unwrap().shard_actor_ids, vec!["b-1", "b-2"]);
        router.remove_actor_from_group(&b, "g", "b-1").await.unwrap();
        assert_eq!(router.get_group(&a, "g").await.unwrap().shard_actor_ids, vec!["a-1", "a-2"]);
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
            router.route_task(&a, "g", b"t".to_vec(), RoutingStrategy::Hash).await,
            Err(TaskRouterError::GroupNotFound(_))
        ));
        assert_eq!(router.route_task(&b, "g", b"t".to_vec(), RoutingStrategy::Hash).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn test_round_robin_counters_are_per_tenant() {
        let router = create_test_router();
        let a = ctx_for("tenant-a", "ns");
        let b = ctx_for("tenant-b", "ns");
        for c in [&a, &b] {
            router
                .register_group(c, create_test_group("g", vec!["x".to_string(), "y".to_string()]))
                .await
                .unwrap();
        }
        let key = |c: &RequestContext| GroupKey::new(c, "g").unwrap();

        router.route_task(&a, "g", b"1".to_vec(), RoutingStrategy::RoundRobin).await.unwrap();
        router.route_task(&a, "g", b"2".to_vec(), RoutingStrategy::RoundRobin).await.unwrap();
        router.route_task(&a, "g", b"3".to_vec(), RoutingStrategy::RoundRobin).await.unwrap();
        router.route_task(&b, "g", b"1".to_vec(), RoutingStrategy::RoundRobin).await.unwrap();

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
        router.update_actor_load(&a, "x".to_string(), 10).await.unwrap();
        router.update_actor_load(&b, "y".to_string(), 10).await.unwrap();

        assert_eq!(router.select_least_loaded(&a, &actors).await.unwrap(), "y");
        assert_eq!(router.select_least_loaded(&b, &actors).await.unwrap(), "x");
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
        router.route_task(&a, "g", b"t".to_vec(), RoutingStrategy::Broadcast).await.unwrap();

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
            router.register_group(&none, create_test_group("g", vec![])).await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert!(matches!(router.unregister_group(&none, "g").await, Err(TaskRouterError::MissingTenant)));
        assert!(matches!(router.get_group(&none, "g").await, Err(TaskRouterError::MissingTenant)));
        assert!(matches!(router.list_groups(&none).await, Err(TaskRouterError::MissingTenant)));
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
            router.route_task(&none, "g", vec![], RoutingStrategy::Broadcast).await,
            Err(TaskRouterError::MissingTenant)
        ));
        assert_eq!(
            TaskRouterError::MissingTenant.code(),
            plexspaces_proto::node::v1::TaskRouterErrorCode::TaskRouterErrorMissingTenant
        );
    }
}
