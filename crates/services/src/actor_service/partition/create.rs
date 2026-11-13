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
    ActorFactory, ActorSpawnSpec, RequestContext, RequestContextExt,
    ServiceLocator as ServiceLocatorTrait,
};
use plexspaces_proto::actor::v1::{
    CreateShardGroupRequest, CreateShardGroupResponse, ShardGroup, ShardGroupState,
    SpawnActorRequest,
};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::v1::actor::ActorConfig;

use super::key::ShardGroupKey;
use crate::actor_service::ActorServiceImpl;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What every shard of a group is spawned from: the group's actor type (resolved through the
/// virtual actor definitions) and the definition's spawn settings.
struct ShardSpawnPlan {
    role: String,
    resolved_actor_type: String,
    definition_spec: Option<ActorSpawnSpec>,
}

impl ShardSpawnPlan {
    /// The spawn spec of the shard named `name`, with the shard's actor config.
    fn spec_for(&self, ctx: &RequestContext, name: String, shard_config: ActorConfig) -> ActorSpawnSpec {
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
                self.registry_node_ids(ctx, placement, local_node_id).await?
            }
            Some(placement) if strategy == NodePlacementStrategy::NodePlacementStrategyNodeIds => {
                placement.node_ids.clone()
            }
            _ => vec![local_node_id.to_string()],
        };

        if target_nodes.is_empty() {
            return Err("Placement produced no target nodes for shard group creation".into());
        }

        Ok(target_nodes)
    }

    /// The ids of the nodes the node registry lists for the placement's cluster (the local
    /// cluster when the placement names none).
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
            .ok_or_else(|| "NodeRegistry not available for from_registry placement".to_string())?;
        let local_cluster = self
            .service_locator
            .get_node_config()
            .await
            .map(|config| config.cluster_name)
            .unwrap_or_default();
        let cluster = if placement.cluster.is_empty() {
            if local_cluster.is_empty() {
                None
            } else {
                Some(local_cluster.as_str())
            }
        } else {
            Some(placement.cluster.as_str())
        };
        let (registrations, _) = node_registry
            .list_nodes(ctx, cluster, 1000, "")
            .await
            .map_err(|e| format!("list_nodes failed: {}", e))?;
        if registrations.is_empty() {
            tracing::warn!(
                local_node_id = %local_node_id,
                list_cluster_filter = ?cluster,
                node_config_cluster_name = %local_cluster,
                placement_cluster_field = %placement.cluster,
                "from_registry placement: list_nodes returned zero members (SWIM/cache empty or cluster label filter excluded all nodes)"
            );
        }
        Ok(registrations
            .into_iter()
            .map(|registration| registration.node_id)
            .collect())
    }

    /// Internal implementation of create_shard_group (used by both gRPC and trait)
    pub(in crate::actor_service) async fn create_shard_group_internal(
        &self,
        ctx: &RequestContext,
        req: CreateShardGroupRequest,
    ) -> Result<CreateShardGroupResponse, BoxError> {
        let config = Self::validate_create_request(&req)?;
        // The existence check precedes any spawn: a duplicate must not leave shards behind.
        self.ensure_group_absent(ctx, &config.group_id).await?;
        let shard_actor_ids = self.spawn_shards(ctx, &req, config).await?;
        let group = Self::new_shard_group(&req, config, shard_actor_ids);

        self.register_shard_group(ctx, &config.group_id, &group).await;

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
    /// shard count in `1..=1_000_000_000`, and an actor type.
    fn validate_create_request(
        req: &CreateShardGroupRequest,
    ) -> Result<&plexspaces_proto::actor::v1::DataParallelConfig, BoxError> {
        let config = req.config.as_ref().ok_or("config is required")?;
        if config.shard_count == 0 {
            return Err("config.shard_count must be >= 1".into());
        }
        if config.shard_count > 1_000_000_000 {
            return Err("config.shard_count must be <= 1000000000".into());
        }
        if config.group_id.is_empty() {
            return Err("config.group_id is required".into());
        }
        if req.actor_type.is_empty() {
            return Err("actor_type is required".into());
        }
        Ok(config)
    }

    /// Fails when the caller's tenant already has a group `group_id`.
    async fn ensure_group_absent(&self, ctx: &RequestContext, group_id: &str) -> Result<(), BoxError> {
        let groups = self.shard_groups.read().await;
        if groups.contains_key(&ShardGroupKey::new(ctx, group_id)) {
            return Err(format!("ShardGroup {} already exists", group_id).into());
        }
        Ok(())
    }

    /// Spawns the group's shards round-robin over the target nodes and returns their ids in
    /// shard order. A shard that fails to spawn fails the call; the spawn helpers stop the
    /// shards spawned before it.
    async fn spawn_shards(
        &self,
        ctx: &RequestContext,
        req: &CreateShardGroupRequest,
        config: &plexspaces_proto::actor::v1::DataParallelConfig,
    ) -> Result<Vec<String>, BoxError> {
        let group_id = config.group_id.as_str();
        let shard_count = config.shard_count;
        let registry = self
            .service_locator
            .actor_registry()
            .await
            .ok_or_else(|| "ActorRegistry not available".to_string())?;
        let local_node_id = registry.local_node_id();

        let target_nodes = self
            .resolve_shard_group_target_nodes(ctx, config.placement.as_ref(), local_node_id)
            .await?;

        let actor_factory = self
            .service_locator
            .get_actor_factory()
            .await
            .ok_or_else(|| "Actor factory not available".to_string())?;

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
                    shard_id,
                    &actor_id_base,
                    target_node,
                    shard_config,
                    &shard_actor_ids,
                )
                .await
            } else {
                self.spawn_remote_shard(
                    ctx,
                    &plan,
                    actor_factory.as_ref(),
                    &actor_id_base,
                    target_node,
                    shard_config,
                    &shard_actor_ids,
                )
                .await
            };
            shard_actor_ids.push(spawned?);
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

    /// Stops the shards spawned so far, after a later shard failed to spawn.
    async fn stop_spawned_shards(
        &self,
        ctx: &RequestContext,
        actor_factory: &dyn ActorFactory,
        spawned: &[String],
    ) {
        for spawned_id in spawned {
            if let Ok(spawned_id) = self.parse_canonical_actor_id(spawned_id) {
                let _ = actor_factory.stop_actor(ctx, &spawned_id).await;
            }
        }
    }

    /// Spawns one shard on this node and returns its canonical id; on failure the shards
    /// spawned before it (`spawned`) are stopped.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_local_shard(
        &self,
        ctx: &RequestContext,
        plan: &ShardSpawnPlan,
        actor_factory: &dyn ActorFactory,
        shard_id: u32,
        actor_id_base: &str,
        target_node: &str,
        shard_config: ActorConfig,
        spawned: &[String],
    ) -> Result<String, BoxError> {
        let full_id = self
            .build_canonical_actor_id(
                actor_id_base,
                &plan.resolved_actor_type,
                ctx.namespace(),
                target_node,
            )
            .map_err(|e| e.to_string())?;

        let shard_spawn_spec = plan.spec_for(ctx, full_id.name().to_string(), shard_config);
        match actor_factory
            .spawn_actor(ctx, &shard_spawn_spec, vec![])
            .await
        {
            Ok(_sender) => Ok(full_id.to_string()),
            Err(e) => {
                self.stop_spawned_shards(ctx, actor_factory, spawned).await;
                Err(format!("Failed to spawn shard {} (local): {}", shard_id, e).into())
            }
        }
    }

    /// Spawns one shard on `target_node` through its ActorService and returns the actor ref it
    /// answered with; when the node fails to answer with a ref, the shards spawned before it
    /// (`spawned`) are stopped.
    #[allow(clippy::too_many_arguments)]
    async fn spawn_remote_shard(
        &self,
        ctx: &RequestContext,
        plan: &ShardSpawnPlan,
        actor_factory: &dyn ActorFactory,
        actor_id_base: &str,
        target_node: &str,
        shard_config: ActorConfig,
        spawned: &[String],
    ) -> Result<String, BoxError> {
        let remote_actor_id = self
            .build_canonical_actor_id(
                actor_id_base,
                &plan.resolved_actor_type,
                ctx.namespace(),
                target_node,
            )
            .map_err(|e| e.to_string())?;
        let remote_spawn_spec = plan.spec_for(ctx, remote_actor_id.name().to_string(), shard_config);
        let channel = self
            .service_locator
            .get_actor_service_client(target_node)
            .await
            .map_err(|e| format!("Failed to get client for node {}: {}", target_node, e))?;
        let mut client = plexspaces_actor::grpc_client!(plexspaces_proto::ActorServiceClient, channel);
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
            .map_err(|e| format!("Remote spawn to {} failed: {}", target_node, e))?;
        let actor_ref = spawn_response.into_inner().actor_ref;
        if actor_ref.is_empty() {
            self.stop_spawned_shards(ctx, actor_factory, spawned).await;
            return Err(format!("Remote spawn to {} returned empty actor_ref", target_node).into());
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

    fn refusal(req: &CreateShardGroupRequest) -> String {
        ActorServiceImpl::validate_create_request(req)
            .err()
            .expect("the request is refused")
            .to_string()
    }

    #[test]
    fn a_request_needs_a_config_a_bounded_shard_count_a_group_id_and_an_actor_type() {
        assert_eq!(refusal(&CreateShardGroupRequest::default()), "config is required");
        assert_eq!(
            refusal(&request("g", 0, "worker")),
            "config.shard_count must be >= 1"
        );
        assert_eq!(
            refusal(&request("g", 1_000_000_001, "worker")),
            "config.shard_count must be <= 1000000000"
        );
        assert_eq!(
            refusal(&request("", 1, "worker")),
            "config.group_id is required"
        );
        assert_eq!(refusal(&request("g", 1, "")), "actor_type is required");
    }

    #[test]
    fn a_valid_request_yields_its_config_at_both_shard_count_bounds() {
        for shard_count in [1, 1_000_000_000] {
            let req = request("g", shard_count, "worker");
            let config = ActorServiceImpl::validate_create_request(&req).unwrap();
            assert_eq!((config.group_id.as_str(), config.shard_count), ("g", shard_count));
        }
    }

    #[test]
    fn a_shard_config_is_the_requests_tagged_with_the_group_and_its_placement() {
        let mut req = request("g", 2, "worker");
        req.shard_config = Some(ActorConfig {
            max_mailbox_size: 7,
            actor_groups: vec!["existing".to_string()],
            ..Default::default()
        });
        let config = req.config.clone().unwrap();

        // No placement: the shard keeps its own resource requirements.
        let plain = ActorServiceImpl::shard_actor_config(&req, &config);
        assert_eq!(plain.max_mailbox_size, 7);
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
}
