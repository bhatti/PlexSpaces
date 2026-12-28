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

//! Actor lifecycle RPCs: `SpawnActor` (always local to the node that receives it) and
//! `DeleteActor`.

use std::collections::HashMap;
use std::sync::Arc;
use tonic::{Request, Response, Status};

use plexspaces_actor::ServiceLocator as _;
use plexspaces_actor::{ActorFactory, ActorId, ActorSpawnSpec, RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::{DeleteActorRequest, SpawnActorRequest, SpawnActorResponse};
use plexspaces_proto::common::v1::{ActorIdentity, Empty};

use super::effective_or;
use super::service::ActorServiceImpl;
use plexspaces_actor::grpc_request_context::authorize_embedded;

impl ActorServiceImpl {
    pub(super) async fn spawn_actor_rpc(
        &self,
        request: Request<SpawnActorRequest>,
    ) -> Result<Response<SpawnActorResponse>, Status> {
        // This is the gRPC handler - it spawns locally on this node
        // gRPC is already remote, so "remote" in the name was redundant
        // The actor is spawned locally on THIS node (the one receiving the gRPC request)
        let (ctx, req) = self.accepted_spawn_request(request).await?;
        let request_id = req.request_id.clone();
        let (spec, actor_type) = Self::validated_spawn_spec(req)?;
        Self::refuse_other_tenant(&ctx, &spec)?;

        let node_id = self.local_node_id.clone();
        let identity_name = spec
            .identity
            .as_ref()
            .map(|identity| identity.name.clone())
            .unwrap_or_default();
        let effective_ctx = Self::spawn_context(&ctx, &spec.namespace, &identity_name)?;
        let effective_namespace = effective_ctx.namespace().to_string();
        let actor_id =
            self.spawn_actor_id(&identity_name, &actor_type, &effective_namespace, &node_id)?;

        let init_args = self
            .initial_args(&effective_ctx, spec.args.clone(), &spec.role)
            .await;

        // Log facets for observability
        let facet_count = spec.facets.len();
        let facet_types: Vec<&str> = spec.facets.iter().map(|f| f.r#type.as_str()).collect();
        tracing::info!(
            actor_id = %actor_id,
            actor_type = %actor_type,
            facet_count = facet_count,
            facet_types = ?facet_types,
            "Spawning actor with facets via gRPC"
        );

        let facet_boxes = self.facets_from_proto(&actor_id, &spec.facets).await?;

        let spawn_spec =
            Self::build_spawn_spec(&effective_ctx, &actor_id, &actor_type, &spec, init_args);

        let spawned_actor_id = self
            .spawn_with_factory(&effective_ctx, &spawn_spec, facet_boxes, &actor_id)
            .await?;

        // Return response with the canonical actor ID string
        Ok(Response::new(SpawnActorResponse {
            request_id,
            actor_ref: spawned_actor_id.to_string(),
            actor: Some(Self::spawned_actor_proto(
                &spawned_actor_id,
                &actor_id,
                actor_type,
                &node_id,
                &effective_namespace,
                &spawn_spec,
                spec,
            )),
        }))
    }

    /// The caller's context and the request, unless the service is shutting down.
    async fn accepted_spawn_request(
        &self,
        request: Request<SpawnActorRequest>,
    ) -> Result<(RequestContext, SpawnActorRequest), Status> {
        // Check if service is accepting requests (not shutting down)
        if self.service_locator.is_shutting_down().await {
            return Err(Status::unavailable(
                "Service is shutting down and not accepting new requests",
            ));
        }

        // Labels for JWT/context derivation live on spec.labels (proto-first spawn contract).
        let labels_for_ctx = request
            .get_ref()
            .spec
            .as_ref()
            .map(|s| s.labels.clone())
            .unwrap_or_default();

        // Create RequestContext from request metadata (before consuming request)
        let ctx = self
            .caller_context(request.metadata(), request.extensions(), &labels_for_ctx)
            .await?;
        Ok((ctx, request.into_inner()))
    }

    /// The spawn spec and actor type of a `SpawnActor` request, once the request is valid: a
    /// single instance, a spec with an identity naming the actor type. The request's namespace
    /// overrides the spec's.
    fn validated_spawn_spec(req: SpawnActorRequest) -> Result<(ActorSpawnSpec, String), Status> {
        if req.instances_count > 1 {
            return Err(Status::invalid_argument(
                "instances_count > 1 is not supported on SpawnActor; use SpawnActorsRequest",
            ));
        }

        let mut spec = req
            .spec
            .ok_or_else(|| Status::invalid_argument("spec is required"))?;
        if !req.namespace.is_empty() {
            spec.namespace = req.namespace.clone();
        }

        let identity = spec
            .identity
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("spec.identity is required"))?;
        if identity.actor_type.is_empty() {
            return Err(Status::invalid_argument(
                "spec.identity.actor_type is required",
            ));
        }
        let actor_type = identity.actor_type.clone();
        Ok((spec, actor_type))
    }

    /// Refuses a spec that names a tenant other than the caller's. An empty tenant means "the
    /// caller's". The one check shared by `SpawnActor` and `SpawnActors`.
    ///
    /// Decision: the service refuses with an explicit `PermissionDenied` before the factory is
    /// reached, so a cross-tenant request is told apart from a factory failure (`Internal`) and
    /// never gets to build a behavior. The factory repeats the check as defence in depth.
    /// Rejected alternatives: leaving it to the factory (a generic `Internal` error), and
    /// overwriting the tenant with the caller's (which hid a request for another tenant).
    ///
    /// # Errors
    /// `PermissionDenied` ("Tenant isolation violation").
    pub(super) fn refuse_other_tenant(
        ctx: &RequestContext,
        spec: &ActorSpawnSpec,
    ) -> Result<(), Status> {
        if spec.tenant_id.is_empty() || spec.tenant_id == ctx.tenant_id() {
            return Ok(());
        }
        Err(Status::permission_denied(format!(
            "Tenant isolation violation: caller tenant '{}' cannot spawn an actor in a different tenant",
            ctx.tenant_id()
        )))
    }

    /// The factory spawn spec: the request's spec resolved to the spawned actor's identity,
    /// scope and init args. A tenant the spec names has already been checked against the
    /// caller's by [`Self::refuse_other_tenant`].
    fn build_spawn_spec(
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
        spec: &ActorSpawnSpec,
        init_args: HashMap<String, String>,
    ) -> ActorSpawnSpec {
        ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: actor_id.name().to_string(),
                actor_type: actor_type.to_string(),
            }),
            role: spec.role.clone(),
            namespace: ctx.namespace().to_string(),
            tenant_id: effective_or(&spec.tenant_id, ctx.tenant_id()),
            visibility: spec.visibility,
            behavior_kind: spec.behavior_kind.clone(),
            args: init_args,
            facets: spec.facets.clone(),
            config: spec.config.clone(),
            labels: spec.labels.clone(),
            register_in_object_registry: spec.register_in_object_registry,
            enforce_unique_placement: spec.enforce_unique_placement,
            placement_strategy: spec.placement_strategy,
        }
    }

    /// The proto `Actor` returned for a spawned actor.
    fn spawned_actor_proto(
        spawned_actor_id: &str,
        actor_id: &ActorId,
        actor_type: String,
        node_id: &str,
        namespace: &str,
        spawn_spec: &ActorSpawnSpec,
        spec: ActorSpawnSpec,
    ) -> plexspaces_proto::v1::actor::Actor {
        use plexspaces_proto::v1::actor::{Actor as ProtoActor, ActorState};
        ProtoActor {
            actor_id: spawned_actor_id.to_string(),
            name: actor_id.name().to_string(),
            actor_type,
            state: ActorState::ActorStateActive as i32,
            node_id: node_id.to_string(),
            vm_id: String::new(),
            actor_state: plexspaces_actor::wasm_init_payload(spawn_spec, actor_id),
            metadata: None,
            config: spec.config,
            metrics: None,
            facets: spec.facets, // Return facets in response
            actor_state_schema_version: 0,
            error_message: String::new(),
            namespace: namespace.to_string(),
        }
    }

    /// Spawns the actor locally through the ActorFactory and returns the id it was given
    /// (falling back to `actor_id`).
    async fn spawn_with_factory(
        &self,
        ctx: &RequestContext,
        spawn_spec: &ActorSpawnSpec,
        facet_boxes: Vec<Box<dyn plexspaces_facet::Facet>>,
        actor_id: &ActorId,
    ) -> Result<String, Status> {
        // Use ActorFactory to spawn the actor locally
        let actor_factory_opt: Option<Arc<dyn ActorFactory>> =
            self.service_locator.get_actor_factory().await;
        let Some(factory) = actor_factory_opt else {
            return Err(Status::internal(
                "ActorFactory not available in ServiceLocator",
            ));
        };

        let facet_count = spawn_spec.facets.len();
        let spawned_actor_ref = factory
            .spawn_actor(ctx, spawn_spec, facet_boxes)
            .await
            .map_err(|e| crate::internal_failure::factory_status("spawn actor", &e))?;

        // Record metrics for facet attachment
        if facet_count > 0 {
            metrics::counter!("plexspaces_actor_spawn_with_facets_total").increment(1);
            metrics::counter!("plexspaces_actor_facets_attached_total")
                .increment(facet_count as u64);
        }

        Ok(spawned_actor_ref
            .actor_id()
            .unwrap_or_else(|| actor_id.to_string()))
    }

    /// The canonical id of the actor to spawn: the named identity (a canonical name must target
    /// this node), or a generated name when none was given.
    fn spawn_actor_id(
        &self,
        name: &str,
        actor_type: &str,
        namespace: &str,
        node_id: &str,
    ) -> Result<ActorId, Status> {
        if !name.is_empty() {
            if let Ok(parsed) = ActorId::from_canonical(name) {
                if parsed.node_id() != node_id {
                    return Err(Status::invalid_argument(format!(
                        "Actor '{}' targets node '{}' but this service only spawns on local node '{}'",
                        name,
                        parsed.node_id(),
                        node_id
                    )));
                }
                Ok(parsed)
            } else {
                self.build_canonical_actor_id(name, actor_type, namespace, node_id)
            }
        } else {
            self.build_canonical_actor_id(
                &Self::anonymous_actor_name(),
                actor_type,
                namespace,
                node_id,
            )
        }
    }

    /// The init args of the spawn: the requested ones, or those of the role's virtual actor
    /// definition when none were given.
    async fn initial_args(
        &self,
        ctx: &RequestContext,
        args: HashMap<String, String>,
        role: &str,
    ) -> HashMap<String, String> {
        if args.is_empty() && !role.is_empty() {
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                if let Some(definition) = manager
                    .get_virtual_actor_definition(ctx, ctx.namespace(), role)
                    .await
                {
                    return definition.spec.args;
                }
            }
        }
        args
    }

    /// Facets for the spawn, built through the FacetRegistry. A facet that fails to build is
    /// skipped rather than failing the whole spawn.
    async fn facets_from_proto(
        &self,
        actor_id: &ActorId,
        facets: &[plexspaces_proto::v1::common::Facet],
    ) -> Result<Vec<Box<dyn plexspaces_facet::Facet>>, Status> {
        let mut facet_boxes: Vec<Box<dyn plexspaces_facet::Facet>> = Vec::new();
        if facets.is_empty() {
            return Ok(facet_boxes);
        }
        // Get FacetRegistry from ServiceLocator
        let facet_registry_wrapper = self
            .service_locator
            .get_facet_registry()
            .await
            .ok_or_else(|| Status::internal("FacetRegistry not available in ServiceLocator"))?;
        let facet_registry = facet_registry_wrapper.inner();

        for proto_facet in facets {
            match plexspaces_actor::create_facet_from_proto(proto_facet, facet_registry).await {
                Ok(facet_box) => {
                    facet_boxes.push(facet_box);
                }
                Err(e) => {
                    tracing::warn!(
                        actor_id = %actor_id,
                        facet_type = %proto_facet.r#type,
                        error = %e,
                        "Failed to create facet, skipping"
                    );
                    // Continue with other facets rather than failing entirely
                }
            }
        }
        Ok(facet_boxes)
    }

    pub(super) async fn delete_actor_rpc(
        &self,
        request: Request<DeleteActorRequest>,
    ) -> Result<Response<Empty>, Status> {
        self.check_accepting_requests().await?;
        let ctx = self
            .caller_context(
                request.metadata(),
                request.extensions(),
                &Default::default(),
            )
            .await?;

        let req = request.into_inner();
        let routing_ctx = Self::routing_context(&ctx, &req.namespace)?;

        if req.actor_id.is_empty() {
            return Err(Status::invalid_argument("actor_id is required"));
        }
        // A canonical id names its own namespace; the factory checks tenant and namespace again.
        authorize_embedded(&routing_ctx, &req.actor_id)?;

        // Resolve name:type shorthand or canonical ID to a fully-qualified canonical ID.
        let canonical_id = self
            .canonical_actor_id_from_client_target(&routing_ctx, &req.actor_id)
            .await
            .unwrap_or_else(|| req.actor_id.clone());

        let actor_id = plexspaces_actor::ActorId::from_canonical(&canonical_id).map_err(|e| {
            Status::invalid_argument(format!("Invalid actor_id '{}': {}", req.actor_id, e))
        })?;

        // Fail closed: without the registry the role requirement cannot be checked.
        self.service_locator
            .actor_registry()
            .await
            .ok_or_else(|| Status::internal("ActorRegistry not available"))?
            .authorize_control(&routing_ctx, &actor_id)
            .await
            .map_err(|e| Status::permission_denied(e.to_string()))?;
        let factory = self
            .service_locator
            .get_actor_factory()
            .await
            .ok_or_else(|| Status::internal("ActorFactory not available"))?;

        factory
            .stop_actor(&routing_ctx, &actor_id)
            .await
            .map_err(|e| crate::internal_failure::factory_status("stop actor", &e))?;

        Ok(Response::new(Empty {}))
    }
}
