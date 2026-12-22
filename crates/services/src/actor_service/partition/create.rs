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

//! Creating a ShardGroup: choosing the nodes the shards are placed on, spawning the shard
//! actors there and registering the group.

use plexspaces_actor::monitoring::record_node_shard_groups_created;
use plexspaces_actor::{
    ActorFactory, ActorRegistry, ActorSpawnSpec, RequestContext, RequestContextExt,
    ServiceLocator as ServiceLocatorTrait,
};
use plexspaces_proto::actor::v1::{
    CreateShardGroupRequest, CreateShardGroupResponse, DeleteActorRequest, ShardGroup,
    ShardGroupState, SpawnActorRequest,
};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::v1::actor::ActorConfig;

use super::key::{is_stopping, shard_group_stopping, ShardGroupKey};
use crate::actor_service::ActorServiceImpl;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Fixed texts of the create failures whose cause is internal; the cause is logged at debug level
/// because a store or transport error would name addresses and services to the caller.
pub(in crate::actor_service) const NODE_LIST_FAILED: &str =
    "Failed to list the nodes of the cluster";
pub(in crate::actor_service) const SERVICE_UNAVAILABLE: &str =
    "A service needed to create the ShardGroup is not available";
const SHARD_ID_FAILED: &str = "Failed to build the id of a shard";
const SHARD_SPAWN_FAILED: &str = "Failed to spawn a shard on this node";

/// The fixed refusal of a delete that left shards running; the group stays so a retry stops them.
pub(in crate::actor_service) const SHARDS_NOT_STOPPED: &str =
    "Some shards of the ShardGroup could not be stopped; retry the delete";

/// Longest one shard stop may take, on this node or another. A peer that accepted the connection
/// but never answers, or a shard whose teardown hangs, would otherwise hold the delete (and a
/// failed create) forever.
const SHARD_STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The failure text of a stop that outlasted its bound.
const STOP_TIMED_OUT: &str = "timed out";

/// Runs `stop`, failing it once `limit` has passed.
async fn bounded_stop(
    stop: impl std::future::Future<Output = Result<(), String>>,
    limit: std::time::Duration,
) -> Result<(), String> {
    tokio::time::timeout(limit, stop)
        .await
        .unwrap_or_else(|_| Err(STOP_TIMED_OUT.to_string()))
}

/// Whether a stop failed because the actor is not registered: it is already stopped.
pub(in crate::actor_service) fn is_actor_not_found(
    error: &plexspaces_actor::ActorFactoryError,
) -> bool {
    matches!(error, plexspaces_actor::ActorFactoryError::NotFound(_))
}

/// An INTERNAL status carrying the fixed text `message`; `cause` is only logged.
fn internal_failure(message: &'static str, cause: impl std::fmt::Display) -> BoxError {
    tracing::debug!(error = %cause, failure = message, "ShardGroup create failed");
    Box::new(tonic::Status::internal(message))
}

/// An INVALID_ARGUMENT status: the caller's request is wrong, the node is fine.
fn invalid_argument(message: impl Into<String>) -> BoxError {
    Box::new(tonic::Status::invalid_argument(message))
}

/// A FAILED_PRECONDITION status: the request is valid but the cluster is not in a state it
/// needs.
fn failed_precondition(message: impl Into<String>) -> BoxError {
    Box::new(tonic::Status::failed_precondition(message))
}

/// Most shards one `CreateShardGroup` call spawns. A guest chooses the count and every shard is
/// a spawned actor, so the bound keeps one call from exhausting the node; a larger group is
/// several calls. Rejected: no bound (a count of 10^9 allocates and spawns until the node fails).
pub(in crate::actor_service) const MAX_SHARD_COUNT: u32 = 10_000;

/// Most explicit nodes one placement may name: each entry costs a node lookup per shard round, so
/// the list is capped. 10,000 matches `MAX_SHARD_COUNT` (a shard per node). docs/security.md.
pub(in crate::actor_service) const MAX_PLACEMENT_NODE_IDS: usize = 10_000;

/// The refusal text of a placement list longer than [`MAX_PLACEMENT_NODE_IDS`].
fn placement_nodes_bound_message() -> String {
    format!("config.placement.node_ids must hold at most {MAX_PLACEMENT_NODE_IDS} entries")
}

/// The refusal text of a registry placement over a cluster larger than [`MAX_PLACEMENT_NODE_IDS`].
fn registry_nodes_bound_message() -> String {
    format!("the cluster has more than {MAX_PLACEMENT_NODE_IDS} nodes: name the nodes in placement.node_ids")
}

/// The refusal text of an explicit placement naming a node outside the cluster. It names no node,
/// so it does not say which ids exist.
pub(in crate::actor_service) const PLACEMENT_NODE_NOT_IN_CLUSTER: &str =
    "config.placement.node_ids must name nodes of this cluster";

/// The refusal text of a placement that resolved to no node.
pub(in crate::actor_service) const NO_TARGET_NODES: &str =
    "Placement produced no target nodes for shard group creation";

/// The refusal text of a create for a group that exists.
pub(in crate::actor_service) fn group_exists_message(group_id: &str) -> String {
    format!("ShardGroup {group_id} already exists")
}

/// A group key claimed by a create in progress; released on drop, whether the create ended,
/// failed or was cancelled.
pub(in crate::actor_service) struct GroupReservation {
    being_created: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<ShardGroupKey>>>,
    key: ShardGroupKey,
}

impl Drop for GroupReservation {
    fn drop(&mut self) {
        self.being_created
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// The result of one local stop, shared by every attempt that waits on it.
type SharedStop = futures::future::Shared<futures::future::BoxFuture<'static, Result<(), String>>>;

/// The local stops still running, one per actor and tenant; at most one entry per shard, so the
/// map is bounded by the shards of the node. A stop removes its own entry when it ends.
pub(in crate::actor_service) type LocalStops =
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<(String, String), SharedStop>>>;

/// Removes a stop's entry from [`LocalStops`] when the stop task ends, finished or panicked.
struct LocalStopEntry {
    stops: LocalStops,
    key: (String, String),
}

impl Drop for LocalStopEntry {
    fn drop(&mut self) {
        self.stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// What every shard of a group is spawned from: the group's actor type (resolved through the
/// virtual actor definitions) and the definition's spawn settings.
struct ShardSpawnPlan {
    role: String,
    resolved_actor_type: String,
    definition_spec: Option<ActorSpawnSpec>,
}

impl ShardSpawnPlan {
    /// The spawn spec of the shard named `name`, with the shard's actor config.
    fn spec_for(
        &self,
        ctx: &RequestContext,
        name: String,
        shard_config: ActorConfig,
    ) -> ActorSpawnSpec {
        ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name,
                actor_type: self.resolved_actor_type.clone(),
            }),
            role: self.role.clone(),
            namespace: ctx.namespace().to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            visibility: self
                .definition_spec
                .as_ref()
                .map(|spec| spec.visibility)
                .unwrap_or_default(),
            behavior_kind: self
                .definition_spec
                .as_ref()
                .map(|spec| spec.behavior_kind.clone())
                .unwrap_or_default(),
            args: self
                .definition_spec
                .as_ref()
                .map(|spec| spec.args.clone())
                .unwrap_or_default(),
            facets: vec![],
            config: Some(shard_config),
            labels: std::collections::HashMap::new(),
            ..Default::default()
        }
    }
}

impl ActorServiceImpl {
    /// Resolve the target node IDs for shard placement.
    ///
    /// Strategy controls resolution semantics:
    /// - `FROM_REGISTRY` ignores `node_ids` and lists currently known nodes.
    /// - `NODE_IDS` uses only the explicit `node_ids`.
    /// - `SAME_NODE`, `UNSPECIFIED`, or no placement target the local node.
    pub(in crate::actor_service) async fn resolve_shard_group_target_nodes(
        &self,
        ctx: &RequestContext,
        placement: Option<&plexspaces_proto::actor::v1::NodePlacement>,
        local_node_id: &str,
    ) -> Result<Vec<String>, BoxError> {
        use plexspaces_proto::actor::v1::NodePlacementStrategy;

        let strategy = placement
            .and_then(|p| NodePlacementStrategy::try_from(p.strategy).ok())
            .unwrap_or(NodePlacementStrategy::NodePlacementStrategyUnspecified);

        let target_nodes = match placement {
            Some(placement)
                if strategy == NodePlacementStrategy::NodePlacementStrategyFromRegistry =>
            {
                self.registry_node_ids(ctx, placement, local_node_id)
                    .await?
            }
            Some(placement) if strategy == NodePlacementStrategy::NodePlacementStrategyNodeIds => {
                self.explicit_node_ids(ctx, placement, local_node_id)
                    .await?
            }
            _ => vec![local_node_id.to_string()],
        };

        if target_nodes.is_empty() {
            return Err(failed_precondition(NO_TARGET_NODES));
        }

        Ok(target_nodes)
    }

    /// The nodes a placement names, each of which must be this node or a node the registry lists
    /// for the cluster (as `FROM_REGISTRY` places): a guest may not address any other node.
    async fn explicit_node_ids(
        &self,
        ctx: &RequestContext,
        placement: &plexspaces_proto::actor::v1::NodePlacement,
        local_node_id: &str,
    ) -> Result<Vec<String>, BoxError> {
        if placement.node_ids.iter().all(|id| id == local_node_id) {
            return Ok(placement.node_ids.clone());
        }
        let known: std::collections::HashSet<String> = self
            .registry_node_ids(ctx, placement, local_node_id)
            .await?
            .into_iter()
            .collect();
        if placement
            .node_ids
            .iter()
            .any(|id| id != local_node_id && !known.contains(id))
        {
            return Err(invalid_argument(PLACEMENT_NODE_NOT_IN_CLUSTER));
        }
        Ok(placement.node_ids.clone())
    }

    /// The cluster this node belongs to; empty when the node config names none.
    async fn local_cluster_name(&self) -> String {
        self.service_locator
            .get_node_config()
            .await
            .map(|config| config.cluster_name)
            .unwrap_or_default()
    }

    /// The ids of the nodes the registry lists for this node's cluster, or `None` when it cannot
    /// be read (a stop then dials every node: an unreadable registry says nothing about a node).
    async fn listed_node_ids(
        &self,
        ctx: &RequestContext,
    ) -> Option<std::collections::HashSet<String>> {
        let node_registry = self.service_locator.get_node_registry().await?;
        let local_cluster = self.local_cluster_name().await;
        let cluster = (!local_cluster.is_empty()).then_some(local_cluster.as_str());
        match plexspaces_actor::list_all_nodes(node_registry.as_ref(), ctx, cluster).await {
            Ok(nodes) => Some(nodes.into_iter().map(|node| node.node_id).collect()),
            Err(error) => {
                tracing::debug!(error = %error, "Could not list the nodes to stop shards on");
                None
            }
        }
    }

    /// The ids of the nodes the node registry lists for the placement's cluster (the local
    /// cluster when the placement names none); more than [`MAX_PLACEMENT_NODE_IDS`] are refused.
    ///
    /// A seed node keeps its placeholder id until a probe has reached it and learned its real
    /// one, so a placeholder is a node that has not answered yet: it is not a target, and a dead
    /// seed cannot fail a placement that the live nodes could serve.
    async fn registry_node_ids(
        &self,
        ctx: &RequestContext,
        placement: &plexspaces_proto::actor::v1::NodePlacement,
        local_node_id: &str,
    ) -> Result<Vec<String>, BoxError> {
        let node_registry = self
            .service_locator
            .get_node_registry()
            .await
            .ok_or_else(|| internal_failure(SERVICE_UNAVAILABLE, "NodeRegistry not available"))?;
        let local_cluster = self.local_cluster_name().await;
        // A guest chooses the placement, so it may place shards only in this node's own cluster.
        if !placement.cluster.is_empty() && placement.cluster != local_cluster {
            return Err(invalid_argument(
                "placement.cluster must be the cluster of this node",
            ));
        }
        let cluster = (!local_cluster.is_empty()).then_some(local_cluster.as_str());
        let registrations = plexspaces_actor::list_all_nodes(node_registry.as_ref(), ctx, cluster)
            .await
            .map_err(|e| internal_failure(NODE_LIST_FAILED, e))?;
        if registrations.is_empty() {
            tracing::warn!(
                local_node_id = %local_node_id,
                list_cluster_filter = ?cluster,
                node_config_cluster_name = %local_cluster,
                placement_cluster_field = %placement.cluster,
                "from_registry placement: list_nodes returned zero members (SWIM/cache empty or cluster label filter excluded all nodes)"
            );
        }
        // Placing on a prefix of a larger cluster would be an arbitrary choice, so it is refused.
        if registrations.len() > MAX_PLACEMENT_NODE_IDS {
            return Err(failed_precondition(registry_nodes_bound_message()));
        }
        Ok(registrations
            .into_iter()
            .map(|registration| registration.node_id)
            .filter(|node_id| !crate::NodeRegistry::is_unknown_node_id(node_id))
            .collect())
    }

    /// Internal implementation of create_shard_group (used by both gRPC and trait)
    pub(in crate::actor_service) async fn create_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: CreateShardGroupRequest,
    ) -> Result<CreateShardGroupResponse, BoxError> {
        let config = Self::validate_create_request(&req)?;
        // Held until the group is registered or the call fails: a concurrent create of the same
        // key is refused before it spawns, so no shard is left without a group.
        let _reservation = self.reserve_group_key(ctx, &config.group_id).await?;
        let shard_actor_ids = self.spawn_shards(ctx, &req, config).await?;
        let group = Self::new_shard_group(&req, config, shard_actor_ids);

        self.register_shard_group(ctx, &config.group_id, &group)
            .await;

        record_node_shard_groups_created(ctx, self.local_node_id.as_str());

        tracing::info!(
            group_id = %config.group_id,
            shard_count = config.shard_count,
            "Created ShardGroup"
        );

        Ok(CreateShardGroupResponse {
            request_id: req.request_id.clone(),
            group: Some(group),
        })
    }

    /// The request's group config, once the request is valid: a config with a group id and a
    /// shard count in `1..=MAX_SHARD_COUNT`, at most `MAX_PLACEMENT_NODE_IDS` placement nodes,
    /// and an actor type.
    fn validate_create_request(
        req: &CreateShardGroupRequest,
    ) -> Result<&plexspaces_proto::actor::v1::DataParallelConfig, BoxError> {
        let config = req
            .config
            .as_ref()
            .ok_or_else(|| invalid_argument("config is required"))?;
        if config.shard_count == 0 {
            return Err(invalid_argument("config.shard_count must be >= 1"));
        }
        if config.shard_count > MAX_SHARD_COUNT {
            return Err(invalid_argument(format!(
                "config.shard_count must be <= {MAX_SHARD_COUNT}"
            )));
        }
        let node_ids = config
            .placement
            .as_ref()
            .map_or(0, |placement| placement.node_ids.len());
        if node_ids > MAX_PLACEMENT_NODE_IDS {
            return Err(invalid_argument(placement_nodes_bound_message()));
        }
        if config.group_id.is_empty() {
            return Err(invalid_argument("config.group_id is required"));
        }
        if req.actor_type.is_empty() {
            return Err(invalid_argument("actor_type is required"));
        }
        Ok(config)
    }

    /// Claims `group_id` of the caller's scope for one create: fails when a group of that id
    /// exists or another create holds it. The claim is taken before the existence check, so a
    /// create that registered its group and released the claim is always seen by the check.
    pub(in crate::actor_service) async fn reserve_group_key(
        &self,
        ctx: &RequestContext,
        group_id: &str,
    ) -> Result<GroupReservation, BoxError> {
        let key = ShardGroupKey::new(ctx, group_id);
        let claimed = self
            .groups_being_created
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
        if !claimed {
            // ABORTED: a concurrent create of the same key, so a retry can succeed.
            let message = format!("ShardGroup {group_id} is already being created");
            return Err(tonic::Status::aborted(message).into());
        }
        let reservation = GroupReservation {
            being_created: self.groups_being_created.clone(),
            key,
        };
        if let Some(existing) = self.shard_groups.read().await.get(&reservation.key) {
            return Err(if is_stopping(existing) {
                shard_group_stopping().into()
            } else {
                tonic::Status::already_exists(group_exists_message(group_id)).into()
            });
        }
        Ok(reservation)
    }

    /// Spawns the group's shards round-robin over the target nodes and returns their ids in
    /// shard order. A shard that fails to spawn fails the call and the shards spawned before it,
    /// local and remote, are stopped.
    async fn spawn_shards(
        &self,
        ctx: &RequestContext,
        req: &CreateShardGroupRequest,
        config: &plexspaces_proto::actor::v1::DataParallelConfig,
    ) -> Result<Vec<String>, BoxError> {
        let group_id = config.group_id.as_str();
        let shard_count = config.shard_count;
        let registry =
            self.service_locator.actor_registry().await.ok_or_else(|| {
                internal_failure(SERVICE_UNAVAILABLE, "ActorRegistry not available")
            })?;
        let local_node_id = registry.local_node_id();

        let target_nodes = self
            .resolve_shard_group_target_nodes(ctx, config.placement.as_ref(), local_node_id)
            .await?;

        // Decision: the group fails before its first shard starts when this node's share does not
        // fit the tenant's actor cap (registration still enforces it). Rejected: spawning and
        // cleaning up the shards that fit.
        let local_shards = (0..shard_count as usize)
            .filter(|index| target_nodes[index % target_nodes.len()] == local_node_id)
            .count();
        registry.ensure_actor_capacity(ctx, local_shards)?;

        let actor_factory = self
            .service_locator
            .get_actor_factory()
            .await
            .ok_or_else(|| internal_failure(SERVICE_UNAVAILABLE, "ActorFactory not available"))?;

        let plan = self.shard_spawn_plan(ctx, &req.actor_type).await;

        let mut shard_actor_ids = Vec::with_capacity(shard_count as usize);

        for shard_id in 0..shard_count {
            let actor_id_base = format!("{}-{}", group_id, ulid::Ulid::new());
            let shard_config = Self::shard_actor_config(req, config);

            let target_node = &target_nodes[shard_id as usize % target_nodes.len()];

            let spawned = if target_node == local_node_id {
                self.spawn_local_shard(
                    ctx,
                    &plan,
                    actor_factory.as_ref(),
                    &actor_id_base,
                    target_node,
                    shard_config,
                )
                .await
            } else {
                self.spawn_remote_shard(ctx, &plan, &actor_id_base, target_node, shard_config)
                    .await
            };
            match spawned {
                Ok(shard_actor_id) => shard_actor_ids.push(shard_actor_id),
                Err(error) => {
                    let running = self
                        .stop_spawned_shards(ctx, &actor_factory, &shard_actor_ids)
                        .await;
                    if !running.is_empty() {
                        tracing::warn!(
                            group_id,
                            shards_running = running.len(),
                            "A failed create left shards running"
                        );
                    }
                    return Err(error);
                }
            }
        }
        Ok(shard_actor_ids)
    }

    /// The actor config of one shard: the request's shard config, tagged with the group and
    /// carrying the group's placement.
    fn shard_actor_config(
        req: &CreateShardGroupRequest,
        config: &plexspaces_proto::actor::v1::DataParallelConfig,
    ) -> ActorConfig {
        let mut shard_config = req.shard_config.clone().unwrap_or_default();
        shard_config.actor_groups.push(config.group_id.clone());
        if config.placement.is_some() {
            use plexspaces_proto::v1::actor::ActorResourceRequirements;
            shard_config.resource_requirements = Some(ActorResourceRequirements {
                placement: config.placement.clone(),
            });
        }
        shard_config
    }

    /// The active group record for the spawned shards.
    fn new_shard_group(
        req: &CreateShardGroupRequest,
        config: &plexspaces_proto::actor::v1::DataParallelConfig,
        shard_actor_ids: Vec<String>,
    ) -> ShardGroup {
        ShardGroup {
            config: Some(config.clone()),
            actor_type: req.actor_type.clone(),
            shard_actor_ids,
            state: ShardGroupState::ShardGroupStateActive as i32,
            created_at: Some(prost_types::Timestamp {
                seconds: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64,
                nanos: 0,
            }),
            metadata: req.metadata.clone(),
            rebalance_status: None,
            barrier_rounds: Default::default(),
        }
    }

    /// The group's role, resolved actor type and the definition's spawn settings.
    async fn shard_spawn_plan(&self, ctx: &RequestContext, actor_type: &str) -> ShardSpawnPlan {
        let role = actor_type.to_string();
        let resolved_actor_type =
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                manager
                    .resolve_actor_type_for_name(ctx, ctx.namespace(), actor_type)
                    .await
            } else {
                actor_type.to_string()
            };
        let definition_spec =
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                manager
                    .get_virtual_actor_definition(ctx, ctx.namespace(), &role)
                    .await
                    .map(|metadata| metadata.spec)
            } else {
                None
            };
        ShardSpawnPlan {
            role,
            resolved_actor_type,
            definition_spec,
        }
    }

    /// Stops shards (failed create, group delete, namespace purge): local ones through the
    /// factory, remote ones through that node's `DeleteActor`; nodes run concurrently, each stop
    /// bounded, a node's shards after its first failure untried. Returns the ids not stopped,
    /// in `spawned` order, so a retry finishes the stop.
    pub(in crate::actor_service) async fn stop_spawned_shards(
        &self,
        ctx: &RequestContext,
        actor_factory: &std::sync::Arc<dyn ActorFactory>,
        spawned: &[String],
    ) -> Vec<String> {
        let mut failed = vec![false; spawned.len()];
        let mut by_node: Vec<Vec<(usize, plexspaces_actor::ActorId)>> = Vec::new();
        for (index, spawned_id) in spawned.iter().enumerate() {
            let Ok(shard_id) = self.parse_canonical_actor_id(spawned_id) else {
                tracing::warn!(actor_id = %spawned_id, "Failed to stop a shard: its id does not parse");
                failed[index] = true;
                continue;
            };
            match by_node
                .iter_mut()
                .find(|shards| shards[0].1.node_id() == shard_id.node_id())
            {
                Some(shards) => shards.push((index, shard_id)),
                None => by_node.push(vec![(index, shard_id)]),
            }
        }
        let any_remote = by_node
            .iter()
            .any(|shards| shards[0].1.node_id() != self.local_node_id.as_str());
        let listed = if any_remote {
            self.listed_node_ids(ctx).await
        } else {
            None
        };
        let results = futures::future::join_all(
            by_node
                .into_iter()
                .map(|shards| self.stop_node_shards(ctx, actor_factory, listed.as_ref(), shards)),
        )
        .await;
        for index in results.into_iter().flatten() {
            failed[index] = true;
        }
        spawned
            .iter()
            .zip(failed)
            .filter_map(|(spawned_id, failed)| failed.then(|| spawned_id.clone()))
            .collect()
    }

    /// Stops the shards of one node in order and returns the indexes of those not stopped; the
    /// first failure ends the node's turn. A remote node missing from `listed` counts as stopped
    /// without a call (dead, left or never registered); a listed one that cannot be reached does not.
    async fn stop_node_shards(
        &self,
        ctx: &RequestContext,
        actor_factory: &std::sync::Arc<dyn ActorFactory>,
        listed: Option<&std::collections::HashSet<String>>,
        shards: Vec<(usize, plexspaces_actor::ActorId)>,
    ) -> Vec<usize> {
        let node_id = shards[0].1.node_id();
        let local = node_id == self.local_node_id.as_str();
        if !local && listed.is_some_and(|nodes| !nodes.contains(node_id)) {
            tracing::debug!(
                node_id,
                shards = shards.len(),
                "Shards of a node the registry does not list count as stopped"
            );
            return Vec::new();
        }
        let mut not_stopped = Vec::new();
        let mut untried = shards.into_iter();
        for (index, shard_id) in untried.by_ref() {
            let stopped = if local {
                bounded_stop(
                    self.local_stop(ctx, actor_factory, &shard_id),
                    SHARD_STOP_TIMEOUT,
                )
                .await
            } else {
                bounded_stop(self.stop_remote_shard(ctx, &shard_id), SHARD_STOP_TIMEOUT).await
            };
            if let Err(error) = stopped {
                tracing::warn!(actor_id = %shard_id, error = %error, "Failed to stop a shard");
                not_stopped.push(index);
                break;
            }
        }
        not_stopped.extend(untried.map(|(index, _)| index));
        not_stopped
    }

    /// The stop of a local shard: one task per actor, so a stop past its bound runs to its end
    /// instead of being cancelled half way, and a retry waits on that stop instead of starting
    /// another. A stop of an unregistered actor counts as stopped.
    fn local_stop(
        &self,
        ctx: &RequestContext,
        actor_factory: &std::sync::Arc<dyn ActorFactory>,
        shard_id: &plexspaces_actor::ActorId,
    ) -> SharedStop {
        use futures::FutureExt as _;
        let key = (ctx.tenant_id().to_string(), shard_id.to_string());
        let mut stops = self
            .local_stops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(running) = stops.get(&key) {
            return running.clone();
        }
        let task = tokio::spawn({
            let (factory, ctx, shard_id) = (actor_factory.clone(), ctx.clone(), shard_id.clone());
            let entry = LocalStopEntry {
                stops: self.local_stops.clone(),
                key: key.clone(),
            };
            async move {
                let _entry = entry;
                match factory.stop_actor(&ctx, &shard_id).await {
                    Err(error) if !is_actor_not_found(&error) => Err(error.to_string()),
                    _ => Ok(()),
                }
            }
        });
        let stop = async move { task.await.unwrap_or_else(|error| Err(error.to_string())) }
            .boxed()
            .shared();
        stops.insert(key, stop.clone());
        stop
    }

    /// Stops the shard `shard_id` on the node that runs it; a node that does not know the shard
    /// has already stopped it.
    async fn stop_remote_shard(
        &self,
        ctx: &RequestContext,
        shard_id: &plexspaces_actor::ActorId,
    ) -> Result<(), String> {
        let clients = self
            .service_locator
            .get_clients_manager()
            .await
            .ok_or_else(|| "ClientsManager not initialized".to_string())?;
        let channel = clients
            .actor_service_client(shard_id.node_id())
            .await
            .map_err(|e| e.to_string())?;
        let mut client =
            plexspaces_actor::grpc_client!(plexspaces_proto::ActorServiceClient, channel);
        let mut request = tonic::Request::new(DeleteActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: shard_id.to_string(),
            namespace: ctx.namespace().to_string(),
            ..Default::default()
        });
        plexspaces_actor::apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
        match client.delete_actor(request).await {
            Err(status) if status.code() != tonic::Code::NotFound => Err(status.to_string()),
            _ => Ok(()),
        }
    }

    /// Spawns one shard on this node and returns its canonical id.
    async fn spawn_local_shard(
        &self,
        ctx: &RequestContext,
        plan: &ShardSpawnPlan,
        actor_factory: &dyn ActorFactory,
        actor_id_base: &str,
        target_node: &str,
        shard_config: ActorConfig,
    ) -> Result<String, BoxError> {
        let full_id = self
            .build_canonical_actor_id(
                actor_id_base,
                &plan.resolved_actor_type,
                ctx.namespace(),
                target_node,
            )
            .map_err(|e| internal_failure(SHARD_ID_FAILED, e))?;

        let shard_spawn_spec = plan.spec_for(ctx, full_id.name().to_string(), shard_config);
        match actor_factory
            .spawn_actor(ctx, &shard_spawn_spec, vec![])
            .await
        {
            Ok(_sender) => Ok(full_id.to_string()),
            Err(e) => Err(internal_failure(SHARD_SPAWN_FAILED, e)),
        }
    }

    /// Spawns one shard on `target_node` through its ActorService and returns the actor ref it
    /// answered with.
    async fn spawn_remote_shard(
        &self,
        ctx: &RequestContext,
        plan: &ShardSpawnPlan,
        actor_id_base: &str,
        target_node: &str,
        shard_config: ActorConfig,
    ) -> Result<String, BoxError> {
        let remote_actor_id = self
            .build_canonical_actor_id(
                actor_id_base,
                &plan.resolved_actor_type,
                ctx.namespace(),
                target_node,
            )
            .map_err(|e| internal_failure(SHARD_ID_FAILED, e))?;
        let remote_spawn_spec =
            plan.spec_for(ctx, remote_actor_id.name().to_string(), shard_config);
        let hop_failed = |detail: String| -> BoxError {
            Box::new(ActorRegistry::remote_hop_error(&remote_actor_id, detail))
        };
        let clients = self
            .service_locator
            .get_clients_manager()
            .await
            .ok_or_else(|| hop_failed("ClientsManager not initialized".to_string()))?;
        let channel = clients
            .actor_service_client(target_node)
            .await
            .map_err(|e| hop_failed(format!("Failed to get client for node {target_node}: {e}")))?;
        let mut client =
            plexspaces_actor::grpc_client!(plexspaces_proto::ActorServiceClient, channel);
        let spawn_req = SpawnActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            spec: Some(remote_spawn_spec),
            namespace: ctx.namespace().to_string(),
            instances_count: 1,
        };
        let mut remote_req = tonic::Request::new(spawn_req);
        plexspaces_actor::apply_request_context_to_grpc_metadata(ctx, remote_req.metadata_mut());
        let spawn_response = client
            .spawn_actor(remote_req)
            .await
            .map_err(|e| hop_failed(format!("Remote spawn to {target_node} failed: {e}")))?;
        let actor_ref = spawn_response.into_inner().actor_ref;
        if actor_ref.is_empty() {
            return Err(hop_failed(format!(
                "Remote spawn to {target_node} returned empty actor_ref"
            )));
        }
        Ok(actor_ref)
    }

    /// Records the group in the node's registry and in the TaskRouter (when there is one).
    async fn register_shard_group(&self, ctx: &RequestContext, group_id: &str, group: &ShardGroup) {
        {
            let mut groups = self.shard_groups.write().await;
            groups.insert(ShardGroupKey::new(ctx, group_id), group.clone());
        }

        if let Some(task_router) = self.service_locator.get_task_router().await {
            if let Err(e) = task_router.register_group(ctx, group.clone()).await {
                tracing::warn!(
                    group_id = %group_id,
                    error = %e,
                    "Failed to register ShardGroup in TaskRouter (non-fatal)"
                );
            } else if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    group_id = %group_id,
                    shard_count = group.shard_actor_ids.len(),
                    "Registered ShardGroup in TaskRouter"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::actor::v1::DataParallelConfig;

    fn request(group_id: &str, shard_count: u32, actor_type: &str) -> CreateShardGroupRequest {
        CreateShardGroupRequest {
            config: Some(DataParallelConfig {
                group_id: group_id.to_string(),
                shard_count,
                ..Default::default()
            }),
            actor_type: actor_type.to_string(),
            ..Default::default()
        }
    }

    /// The gRPC code and message of the refusal: bad input is `INVALID_ARGUMENT`.
    fn refusal(req: &CreateShardGroupRequest) -> (tonic::Code, String) {
        let error = ActorServiceImpl::validate_create_request(req)
            .err()
            .expect("the request is refused");
        let status = error.downcast::<tonic::Status>().expect("a Status");
        (status.code(), status.message().to_string())
    }

    fn invalid(message: impl Into<String>) -> (tonic::Code, String) {
        (tonic::Code::InvalidArgument, message.into())
    }

    #[test]
    fn a_request_needs_a_config_a_bounded_shard_count_a_group_id_and_an_actor_type() {
        assert_eq!(
            refusal(&CreateShardGroupRequest::default()),
            invalid("config is required")
        );
        assert_eq!(
            refusal(&request("g", 0, "worker")),
            invalid("config.shard_count must be >= 1")
        );
        assert_eq!(
            refusal(&request("g", MAX_SHARD_COUNT + 1, "worker")),
            invalid(format!("config.shard_count must be <= {MAX_SHARD_COUNT}"))
        );
        assert_eq!(
            refusal(&request("", 1, "worker")),
            invalid("config.group_id is required")
        );
        assert_eq!(
            refusal(&request("g", 1, "")),
            invalid("actor_type is required")
        );
    }

    #[test]
    fn a_placement_may_name_at_most_the_bounded_number_of_nodes() {
        let with_nodes = |count: usize| {
            let mut req = request("g", 1, "worker");
            let config = req.config.as_mut().unwrap();
            config.placement = Some(plexspaces_proto::actor::v1::NodePlacement {
                node_ids: (0..count).map(|i| format!("node-{i}")).collect(),
                ..Default::default()
            });
            req
        };
        for count in [0, 1, MAX_PLACEMENT_NODE_IDS] {
            assert!(ActorServiceImpl::validate_create_request(&with_nodes(count)).is_ok());
        }
        assert_eq!(
            refusal(&with_nodes(MAX_PLACEMENT_NODE_IDS + 1)),
            invalid(placement_nodes_bound_message())
        );
    }

    #[test]
    fn a_valid_request_yields_its_config_at_both_shard_count_bounds() {
        for shard_count in [1, MAX_SHARD_COUNT] {
            let req = request("g", shard_count, "worker");
            let config = ActorServiceImpl::validate_create_request(&req).unwrap();
            assert_eq!(
                (config.group_id.as_str(), config.shard_count),
                ("g", shard_count)
            );
        }
    }

    #[test]
    fn a_shard_config_is_the_requests_tagged_with_the_group_and_its_placement() {
        let mut req = request("g", 2, "worker");
        req.shard_config = Some(ActorConfig {
            mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 7, ..Default::default() }),
            actor_groups: vec!["existing".to_string()],
            ..Default::default()
        });
        let config = req.config.clone().unwrap();

        // No placement: the shard keeps its own resource requirements.
        let plain = ActorServiceImpl::shard_actor_config(&req, &config);
        assert_eq!(plain.mailbox.as_ref().unwrap().capacity, 7);
        assert_eq!(plain.actor_groups, ["existing", "g"]);
        assert!(plain.resource_requirements.is_none());

        // With a placement: the group's placement is carried into every shard.
        let mut placed_config = config;
        placed_config.placement = Some(Default::default());
        let placed = ActorServiceImpl::shard_actor_config(&req, &placed_config);
        assert_eq!(
            placed.resource_requirements.map(|r| r.placement),
            Some(placed_config.placement)
        );

        // Without a request shard config the default is tagged.
        let bare = request("g", 2, "worker");
        let defaulted = ActorServiceImpl::shard_actor_config(&bare, bare.config.as_ref().unwrap());
        assert_eq!(defaulted.actor_groups, ["g"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_remote_stop_that_never_answers_fails_at_the_bound_and_a_prompt_one_passes() {
        let hung = bounded_stop(
            std::future::pending::<Result<(), String>>(),
            SHARD_STOP_TIMEOUT,
        )
        .await;
        assert_eq!(hung, Err("timed out".to_string()));
        assert_eq!(
            bounded_stop(async { Ok(()) }, SHARD_STOP_TIMEOUT).await,
            Ok(())
        );
        assert_eq!(
            bounded_stop(async { Err("refused".to_string()) }, SHARD_STOP_TIMEOUT).await,
            Err("refused".to_string())
        );
    }
}
