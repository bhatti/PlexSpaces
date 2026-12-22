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

//! Supervisor tree operations — impl ActorService (actor_context trait) for ActorServiceImpl.

use std::sync::Arc;

use async_trait::async_trait;
use tonic::Status;

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::{
    ActorDownNotification, DemonitorActorRequest, LinkActorRequest, MonitorActorRequest,
    UnlinkActorRequest,
};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::ActorServiceClient;

use super::ActorServiceImpl;

type HopError = Box<dyn std::error::Error + Send + Sync>;

impl ActorServiceImpl {
    /// Sends `request` to the node of `actor_id` through `call` and returns the reply. A failed
    /// hop is `ActorRegistry::remote_hop_error`: every caller gets the fixed text.
    async fn remote_call<Req, Resp, Call, Fut>(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        op: &str,
        request: Req,
        call: Call,
    ) -> Result<Resp, HopError>
    where
        Call: FnOnce(ActorServiceClient<plexspaces_actor::NodeChannel>, tonic::Request<Req>) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<Resp>, Status>>,
    {
        let (target, client) = self.remote_actor_client(actor_id).await?;
        let mut request = tonic::Request::new(request);
        plexspaces_actor::apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
        call(client, request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|e| -> HopError {
                Box::new(plexspaces_actor::ActorRegistry::remote_hop_error(
                    &target,
                    format!("{op} failed: {e}"),
                ))
            })
    }

    /// The target actor and the client of its node. A node that cannot be reached fails like a
    /// failed call, so an unknown node id and an unreachable one look alike to a restricted caller.
    async fn remote_actor_client(
        &self,
        actor_id: &str,
    ) -> Result<
        (
            plexspaces_actor::ActorId,
            ActorServiceClient<plexspaces_actor::NodeChannel>,
        ),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let target = self.parse_canonical_actor_id(actor_id).map_err(
            |e: Status| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() },
        )?;
        let sl: Arc<dyn plexspaces_actor::ServiceLocator> = self.service_locator.clone();
        let hop_error = |detail: String| -> HopError {
            Box::new(plexspaces_actor::ActorRegistry::remote_hop_error(
                &target, detail,
            ))
        };
        let clients = sl.get_clients_manager().await.ok_or_else(|| {
            hop_error("client lookup failed: ClientsManager not initialized".to_string())
        })?;
        let channel = clients
            .actor_service_client(target.node_id())
            .await
            .map_err(|e| hop_error(format!("client lookup failed: {e}")))?;
        let client = plexspaces_actor::grpc_client!(ActorServiceClient, channel);
        Ok((target, client))
    }
}

/// Implement ActorService trait from core (for ActorContext)
///
/// Authorization of the in-process trait: guest contexts are restricted by their grant, so every
/// method that names a namespace authorizes it here, whoever calls. Spawns check their specs, the
/// shard-group operations the reply addresses of their messages (inside the `*_internal`
/// functions the gRPC handlers share), send/link/monitor go through the registry's own checks.
/// See `docs/security.md`, "Namespaces confine API callers and deployed code".
#[async_trait]
impl plexspaces_actor::actor_context::ActorService for ActorServiceImpl {
    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<plexspaces_service_traits::SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>>
    {
        // A refusal stays a `Status`, so the caller can tell `PermissionDenied` from a failure.
        let actor_ref_impl = self.spawn_actor_local_from_spec(ctx, spec).await.map_err(
            |e| -> Box<dyn std::error::Error + Send + Sync> {
                match e.downcast::<Status>() {
                    Ok(status) => status,
                    Err(e) => format!("Failed to spawn actor: {}", e).into(),
                }
            },
        )?;
        plexspaces_service_traits::SpawnedActorRef::new(actor_ref_impl.id().clone())
            .map_err(|e| format!("Failed to create SpawnedActorRef: {}", e).into())
    }

    async fn send(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        message: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        self.send_message(actor_id, message, ctx).await
    }

    async fn send_and_wait(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        message: Message,
        timeout: Option<std::time::Duration>,
    ) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
        self.send_message_and_wait(actor_id, message, timeout, ctx.clone())
            .await
    }

    async fn create_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::CreateShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::CreateShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.create_shard_group_internal(ctx, req).await
    }

    async fn bulk_update_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::BulkUpdateShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::BulkUpdateShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.bulk_update_shard_group_internal(ctx, req).await
    }

    async fn map_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::MapShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::MapShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.map_shard_group_internal(ctx, req).await
    }

    async fn scatter_gather(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::ScatterGatherRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::ScatterGatherResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.scatter_gather_internal(ctx, req).await
    }

    async fn broadcast_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::BroadcastShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::BroadcastShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.broadcast_shard_group_internal(ctx, req).await
    }

    async fn reduce_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::ReduceShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::ReduceShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.reduce_shard_group_internal(ctx, req).await
    }

    async fn all_reduce_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::AllReduceShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::AllReduceShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.all_reduce_shard_group_internal(ctx, req).await
    }

    async fn barrier_shard_group(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::BarrierShardGroupRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::BarrierShardGroupResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        self.barrier_shard_group_internal(ctx, req).await
    }

    async fn spawn_actors(
        &self,
        ctx: &RequestContext,
        req: plexspaces_proto::actor::v1::SpawnActorsRequest,
    ) -> Result<
        plexspaces_proto::actor::v1::SpawnActorsResponse,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        self.check_accepting_requests()
            .await
            .map_err(|e| format!("Service not accepting requests: {}", e))?;
        // Boxed as the `Status` itself, so the RPC reports `InvalidArgument` or
        // `PermissionDenied` (`shard_group_status` passes it through).
        Self::check_spawn_bounds(&req.requests)
            .and_then(|()| Self::authorize_spawn_requests(ctx, &req.requests))
            .map_err(|status| -> Box<dyn std::error::Error + Send + Sync> { Box::new(status) })?;

        let request_id = req.request_id.clone();
        let mut results = Vec::new();
        for spawn_req in req.requests {
            self.spawn_instances_for_request(ctx, spawn_req, &mut results)
                .await;
        }
        Ok(plexspaces_proto::actor::v1::SpawnActorsResponse {
            request_id,
            results,
        })
    }

    async fn monitor_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        supervisor_id: &str,
        supervisor_callback: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let request = MonitorActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            supervisor_id: supervisor_id.to_string(),
            supervisor_callback: supervisor_callback.to_string(),
        };
        let reply = self
            .remote_call(
                ctx,
                actor_id,
                "monitor_actor",
                request,
                |mut client, req| async move { client.monitor_actor(req).await },
            )
            .await?;
        Ok(reply.monitor_ref)
    }

    async fn demonitor_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        supervisor_id: &str,
        monitor_ref: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let request = DemonitorActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            supervisor_id: supervisor_id.to_string(),
            monitor_ref: monitor_ref.to_string(),
        };
        self.remote_call(
            ctx,
            actor_id,
            "demonitor_actor",
            request,
            |mut client, req| async move { client.demonitor_actor(req).await },
        )
        .await?;
        Ok(())
    }

    async fn peer_link_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let request = LinkActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            linked_actor_id: linked_actor_id.to_string(),
        };
        self.remote_call(
            ctx,
            actor_id,
            "peer_link_actor",
            request,
            |mut client, req| async move { client.peer_link_actor(req).await },
        )
        .await?;
        Ok(())
    }

    async fn peer_unlink_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        linked_actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let request = UnlinkActorRequest {
            request_id: ulid::Ulid::new().to_string(),
            actor_id: actor_id.to_string(),
            linked_actor_id: linked_actor_id.to_string(),
        };
        self.remote_call(
            ctx,
            actor_id,
            "peer_unlink_actor",
            request,
            |mut client, req| async move { client.peer_unlink_actor(req).await },
        )
        .await?;
        Ok(())
    }

    async fn notify_actor_down(
        &self,
        ctx: &RequestContext,
        supervisor_id: &str,
        actor_id: &str,
        reason: &str,
        monitor_ref: &str,
        is_link_signal: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let request = ActorDownNotification {
            actor_id: actor_id.to_string(),
            supervisor_id: supervisor_id.to_string(),
            reason: reason.to_string(),
            monitor_ref: monitor_ref.to_string(),
            is_link_signal,
        };
        self.remote_call(
            ctx,
            supervisor_id,
            "notify_actor_down",
            request,
            |mut client, req| async move { client.notify_actor_down(req).await },
        )
        .await?;
        Ok(())
    }

    async fn purge_shard_groups_for_namespace(
        &self,
        ctx: &RequestContext,
        namespace: &str,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let tenant_id = ctx.tenant_id().to_string();
        let group_keys_to_purge: Vec<super::partition::ShardGroupKey> = {
            let groups = self.shard_groups.read().await;
            groups
                .keys()
                .filter(|key| key.is_in(&tenant_id, namespace))
                .cloned()
                .collect()
        };

        if group_keys_to_purge.is_empty() {
            return Ok(0);
        }

        let actor_factory = self.service_locator.get_actor_factory().await;
        let task_router = self.service_locator.get_task_router().await;
        let namespace_ctx = ctx.clone().with_namespace(namespace.to_string());

        for key in &group_keys_to_purge {
            let group_id = key.group_id();
            let shard_actor_ids = {
                let groups = self.shard_groups.read().await;
                groups
                    .get(key)
                    .map(|g| g.shard_actor_ids.clone())
                    .unwrap_or_default()
            };

            // Same stop as a delete (local and remote shards, bounded). The groups go either
            // way: the namespace is being destroyed, so a failed undeploy would only keep a
            // namespace nobody can use. Rejected: failing the undeploy on a stop failure.
            let not_stopped = match actor_factory {
                Some(ref factory) => {
                    self.stop_spawned_shards(&namespace_ctx, factory, &shard_actor_ids)
                        .await
                }
                None => shard_actor_ids.clone(),
            };
            if !not_stopped.is_empty() {
                tracing::warn!(
                    group_id = %group_id,
                    namespace = %namespace,
                    shard_ids = ?not_stopped,
                    "Purged a shard group whose shards could not be stopped"
                );
            }

            self.shard_groups.write().await.remove(key);

            if let Some(ref router) = task_router {
                // The groups were registered under the undeployed namespace, not the caller's.
                let _ = router.unregister_group(&namespace_ctx, group_id).await;
            }

            tracing::info!(
                group_id = %group_id,
                namespace = %namespace,
                "Purged shard group for namespace on undeploy"
            );
        }

        Ok(group_keys_to_purge.len())
    }
}

/// Most `SpawnActorRequest`s one `SpawnActors` call carries. Every instance is a spawned actor
/// and the call runs them one after the other, so the batch is capped; a larger one is several
/// calls. Rejected: no bound (one call spawns until the node fails). docs/security.md.
pub(in crate::actor_service) const MAX_SPAWN_REQUESTS: usize = 100;

/// Most instances one `SpawnActorRequest` asks for (`instances_count`); same reason as
/// [`MAX_SPAWN_REQUESTS`]. At most 100,000 spawns per call.
pub(in crate::actor_service) const MAX_SPAWN_INSTANCES: u32 = 1_000;

impl ActorServiceImpl {
    /// Refuses a batch above [`MAX_SPAWN_REQUESTS`] requests or a request above
    /// [`MAX_SPAWN_INSTANCES`] instances, before anything is authorized or spawned.
    ///
    /// Decision: one check in the in-process `spawn_actors`, which the gRPC handler calls, so
    /// both entries share it.
    ///
    /// # Errors
    /// `InvalidArgument` naming the limit.
    pub(super) fn check_spawn_bounds(
        requests: &[plexspaces_proto::actor::v1::SpawnActorRequest],
    ) -> Result<(), Status> {
        if requests.len() > MAX_SPAWN_REQUESTS {
            return Err(Status::invalid_argument(format!(
                "requests must hold at most {MAX_SPAWN_REQUESTS} entries"
            )));
        }
        if requests
            .iter()
            .any(|request| request.instances_count > MAX_SPAWN_INSTANCES)
        {
            return Err(Status::invalid_argument(format!(
                "instances_count must be <= {MAX_SPAWN_INSTANCES}"
            )));
        }
        Ok(())
    }

    /// Authorizes the namespace and the canonical actor id of every request of a batch before
    /// any of them runs, so a refused batch spawns nothing (a request without a spec is
    /// reported on its own later).
    ///
    /// Decision: a refusal refuses the WHOLE batch with one `Status`, not a per-request failure
    /// in the results: a partial batch would already have spawned the permitted siblings, and the
    /// caller could not tell a denial from an ordinary spawn failure. The in-process trait boxes
    /// the `Status` itself (rather than its text) so the RPC reports `PermissionDenied`.
    ///
    /// # Errors
    /// `PermissionDenied` for the first request the caller's grant does not cover.
    pub(super) fn authorize_spawn_requests(
        ctx: &RequestContext,
        requests: &[plexspaces_proto::actor::v1::SpawnActorRequest],
    ) -> Result<(), Status> {
        for request in requests {
            let Some(spec) = request.spec.as_ref() else {
                continue;
            };
            let namespace = if request.namespace.is_empty() {
                &spec.namespace
            } else {
                &request.namespace
            };
            let name = spec
                .identity
                .as_ref()
                .map_or("", |identity| identity.name.as_str());
            Self::spawn_context(ctx, namespace, name)?;
        }
        Ok(())
    }

    /// Spawns the instances one `SpawnActorRequest` asks for, appending one result per instance
    /// (or one failure for the request itself) so a bad request never aborts its siblings.
    async fn spawn_instances_for_request(
        &self,
        ctx: &RequestContext,
        spawn_req: plexspaces_proto::actor::v1::SpawnActorRequest,
        results: &mut Vec<plexspaces_proto::actor::v1::SpawnActorResult>,
    ) {
        let mut base_spec = match spawn_req.spec {
            Some(s) => s,
            None => {
                results.push(plexspaces_proto::actor::v1::SpawnActorResult {
                    success: false,
                    error: "spec is required".to_string(),
                    response: None,
                });
                return;
            }
        };
        if !spawn_req.namespace.is_empty() {
            base_spec.namespace = spawn_req.namespace.clone();
        }
        // Decision: a spec naming another tenant fails this request (as it fails SpawnActor),
        // instead of being silently placed in the caller's tenant. Rejected alternative:
        // overwriting the tenant, which hid a request for another tenant.
        if let Err(status) = Self::refuse_other_tenant(ctx, &base_spec) {
            results.push(plexspaces_proto::actor::v1::SpawnActorResult {
                success: false,
                error: status.message().to_string(),
                response: None,
            });
            return;
        }
        let namespace = super::effective_or(&base_spec.namespace, ctx.namespace());

        let (actor_type, name_prefix) = match base_spec.identity.as_ref() {
            Some(id) if !id.actor_type.is_empty() => (id.actor_type.clone(), id.name.clone()),
            _ => {
                results.push(plexspaces_proto::actor::v1::SpawnActorResult {
                    success: false,
                    error: "spec.identity.actor_type is required".to_string(),
                    response: None,
                });
                return;
            }
        };

        let count = spawn_req.instances_count.max(1);

        for i in 0..count {
            let actor_name = if name_prefix.is_empty() {
                ulid::Ulid::new().to_string()
            } else if count > 1 {
                format!("{}-{}", name_prefix, i)
            } else {
                name_prefix.clone()
            };

            results.push(
                self.spawn_one_instance(ctx, &base_spec, &actor_type, &namespace, actor_name)
                    .await,
            );
        }
    }

    async fn spawn_one_instance(
        &self,
        ctx: &RequestContext,
        base_spec: &plexspaces_actor::ActorSpawnSpec,
        actor_type: &str,
        namespace: &str,
        actor_name: String,
    ) -> plexspaces_proto::actor::v1::SpawnActorResult {
        let failure = |error: String| plexspaces_proto::actor::v1::SpawnActorResult {
            success: false,
            error,
            response: None,
        };
        let actor_id = match self.build_canonical_actor_id(
            &actor_name,
            actor_type,
            namespace,
            &self.local_node_id,
        ) {
            Ok(id) => id,
            Err(e) => return failure(e.to_string()),
        };

        let mut spec_instance = base_spec.clone();
        spec_instance.identity = Some(plexspaces_proto::common::v1::ActorIdentity {
            name: actor_name,
            actor_type: actor_type.to_string(),
        });
        spec_instance.namespace = namespace.to_string();
        // Empty or already the caller's (see `refuse_other_tenant`); made explicit for the factory.
        spec_instance.tenant_id = ctx.tenant_id().to_string();

        match self.spawn_actor_local_from_spec(ctx, &spec_instance).await {
            Ok(_actor_ref) => plexspaces_proto::actor::v1::SpawnActorResult {
                success: true,
                error: String::new(),
                response: Some(plexspaces_proto::actor::v1::SpawnActorResponse {
                    request_id: ulid::Ulid::new().to_string(),
                    actor_ref: actor_id.to_string(),
                    actor: None,
                }),
            },
            Err(e) => failure(e.to_string()),
        }
    }
}

/// The mailbox message that reports `terminated_id`'s end to the receiving actor: `__EXIT__`
/// for an abnormal link signal, `__DOWN__` for a monitor notification, and `None` for a link
/// signal of a normal or shutdown exit (those do not propagate).
pub(super) fn down_or_exit_signal(
    notification: &ActorDownNotification,
    terminated_id: &plexspaces_actor::ActorId,
) -> Option<plexspaces_proto::common::v1::Message> {
    if notification.is_link_signal {
        let abnormal = notification.reason != "normal" && notification.reason != "shutdown";
        return abnormal.then(|| {
            plexspaces_actor::create_exit_message(terminated_id.to_string(), &notification.reason)
        });
    }
    Some(plexspaces_actor::create_down_message(
        terminated_id,
        &notification.monitor_ref,
        &notification.reason,
    ))
}
