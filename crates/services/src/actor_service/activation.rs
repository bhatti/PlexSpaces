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

//! Actor spawn/activation logic for ActorServiceImpl.

use std::sync::Arc;

use plexspaces_actor::{
    ActorId, ActorRef as ActorRefImpl, RequestContextExt, ServiceLocator as ServiceLocatorTrait,
};
use tonic::Status;

use super::{effective_or, ActorServiceImpl};

impl ActorServiceImpl {
    /// Spawn a new actor locally from an [`plexspaces_actor::ActorSpawnSpec`].
    ///
    /// Always materializes on this node via [`ActorFactory`]. Callers targeting another node must
    /// use that node's service.
    pub async fn spawn_actor_local_from_spec(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        input_spec: &plexspaces_actor::ActorSpawnSpec,
    ) -> Result<ActorRefImpl, Box<dyn std::error::Error + Send + Sync>> {
        use plexspaces_actor::ActorSpawnSpec;
        use plexspaces_proto::common::v1::ActorIdentity;

        let identity = Self::required_identity(input_spec)?;
        // Authorized before anything is resolved or spawned; the in-process caller's grant (if
        // any) travels on the derived context.
        let routing_ctx = Self::spawn_context(ctx, &input_spec.namespace, &identity.name)
            .map_err(|status| -> Box<dyn std::error::Error + Send + Sync> { Box::new(status) })?;
        let effective_namespace = routing_ctx.namespace().to_string();

        let (resolved_actor_type, role, init_args) = self
            .resolve_type_role_and_args(&routing_ctx, input_spec, &identity.actor_type, &effective_namespace)
            .await;

        let local_actor_id = self.local_actor_id_for_spawn(
            identity.name.as_str(),
            &resolved_actor_type,
            &effective_namespace,
        )?;

        let actor_factory = self.local_actor_factory(&local_actor_id).await?;

        let facets_proto = input_spec.facets.clone();
        let facet_boxes = self.facets_from_protos(&facets_proto, &local_actor_id).await;

        let spawn_spec = ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: local_actor_id.name().to_string(),
                actor_type: resolved_actor_type.clone(),
            }),
            role,
            namespace: effective_namespace.clone(),
            tenant_id: effective_or(&input_spec.tenant_id, ctx.tenant_id()),
            args: init_args,
            facets: facets_proto,
            ..input_spec.clone()
        };

        // Spawned in the derived context (the spec's namespace, the caller's grant), the same
        // one the actor reference below is built in.
        actor_factory
            .spawn_actor(&routing_ctx, &spawn_spec, facet_boxes)
            .await?;

        let registry = self.get_actor_registry().await;
        Ok(Self::create_actor_ref_for_local_actor(
            &routing_ctx,
            &registry,
            &local_actor_id,
            &self.local_node_id,
        )
        .await)
    }

    /// The spec's identity, which must name an actor type.
    fn required_identity(
        input_spec: &plexspaces_actor::ActorSpawnSpec,
    ) -> Result<&plexspaces_proto::common::v1::ActorIdentity, Box<dyn std::error::Error + Send + Sync>>
    {
        let identity = input_spec.identity.as_ref().ok_or_else(
            || -> Box<dyn std::error::Error + Send + Sync> {
                "spawn_actor_local_from_spec: spec.identity is required".into()
            },
        )?;
        if identity.actor_type.is_empty() {
            return Err("spawn_actor_local_from_spec: spec.identity.actor_type is required".into());
        }
        Ok(identity)
    }

    /// The ActorFactory of this node; `local_actor_id` only names the actor in the error.
    async fn local_actor_factory(
        &self,
        local_actor_id: &ActorId,
    ) -> Result<Arc<dyn plexspaces_actor::ActorFactory>, Box<dyn std::error::Error + Send + Sync>>
    {
        self.service_locator.get_actor_factory().await.ok_or_else(
            || -> Box<dyn std::error::Error + Send + Sync> {
                format!(
                    "ActorFactory not found in ServiceLocator. Ensure Node::start() has been called and ActorFactory is registered. Actor ID would be: {}",
                    local_actor_id
                )
                .into()
            },
        )
    }

    /// Resolves the concrete actor type through the virtual actor definitions, the role (the
    /// requested type when it resolved to another one) and the init args (the role's
    /// definition args when the spec carries none).
    async fn resolve_type_role_and_args(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        input_spec: &plexspaces_actor::ActorSpawnSpec,
        requested_actor_type: &str,
        effective_namespace: &str,
    ) -> (String, String, std::collections::HashMap<String, String>) {
        let resolved_actor_type =
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                manager
                    .resolve_actor_type_for_name(ctx, effective_namespace, requested_actor_type)
                    .await
            } else {
                requested_actor_type.to_string()
            };

        let role = if !input_spec.role.is_empty() {
            input_spec.role.clone()
        } else if resolved_actor_type != requested_actor_type {
            requested_actor_type.to_string()
        } else {
            String::new()
        };

        let mut init_args = input_spec.args.clone();
        if init_args.is_empty() && !role.is_empty() {
            if let Some(manager) = self.service_locator.virtual_actor_manager().await {
                if let Some(definition) = manager
                    .get_virtual_actor_definition(ctx, effective_namespace, &role)
                    .await
                {
                    init_args = definition.spec.args;
                }
            }
        }
        (resolved_actor_type, role, init_args)
    }

    /// The canonical id of the actor to spawn here: the given name (canonical or bare) or a
    /// generated one. A canonical name must already belong to this node.
    fn local_actor_id_for_spawn(
        &self,
        name_for_id: &str,
        resolved_actor_type: &str,
        effective_namespace: &str,
    ) -> Result<ActorId, Box<dyn std::error::Error + Send + Sync>> {
        let to_boxed = |e: Status| -> Box<dyn std::error::Error + Send + Sync> {
            e.to_string().into()
        };
        if name_for_id.is_empty() {
            use std::time::{SystemTime, UNIX_EPOCH};
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            return self
                .build_canonical_actor_id(
                    &format!("actor-{}", timestamp),
                    resolved_actor_type,
                    effective_namespace,
                    &self.local_node_id,
                )
                .map_err(to_boxed);
        }
        if let Ok(parsed) = ActorId::from_canonical(name_for_id) {
            if parsed.node_id() != self.local_node_id {
                return Err(format!(
                    "Cannot spawn actor on remote node '{}' via local ActorService. ActorService always creates actors locally. To spawn on '{}', call that node's ActorService directly.",
                    parsed.node_id(), parsed.node_id()
                )
                .into());
            }
            self.build_canonical_actor_id(
                parsed.name(),
                resolved_actor_type,
                if parsed.namespace().is_empty() {
                    effective_namespace
                } else {
                    parsed.namespace()
                },
                &self.local_node_id,
            )
            .map_err(to_boxed)
        } else {
            self.build_canonical_actor_id(
                name_for_id,
                resolved_actor_type,
                effective_namespace,
                &self.local_node_id,
            )
            .map_err(to_boxed)
        }
    }

    /// Builds the facets of a spawn spec; a facet that cannot be created is skipped with a
    /// warning so the actor still spawns.
    async fn facets_from_protos(
        &self,
        facets_proto: &[plexspaces_proto::common::v1::Facet],
        local_actor_id: &ActorId,
    ) -> Vec<Box<dyn plexspaces_facet::Facet>> {
        let mut facet_boxes: Vec<Box<dyn plexspaces_facet::Facet>> = Vec::new();
        if !facets_proto.is_empty() {
            if let Some(facet_registry_wrapper) = self.service_locator.get_facet_registry().await {
                let facet_registry = facet_registry_wrapper.inner();
                for proto_facet in facets_proto {
                    match plexspaces_actor::create_facet_from_proto(proto_facet, facet_registry)
                        .await
                    {
                        Ok(facet_box) => facet_boxes.push(facet_box),
                        Err(e) => {
                            tracing::warn!(
                                actor_id = %local_actor_id,
                                facet_type = %proto_facet.r#type,
                                error = %e,
                                "spawn_actor_local_from_spec: skip facet"
                            );
                        }
                    }
                }
            }
        }
        facet_boxes
    }
}
