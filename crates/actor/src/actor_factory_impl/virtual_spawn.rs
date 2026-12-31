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

//! Spawning an actor that carries a virtual actor facet.
//!
//! The actor's metadata is recorded in the `VirtualActorManager`, which is the rebuild source
//! for passivation. Eager and prewarm actors then start right away; lazy ones keep only
//! metadata and an index entry until their first message activates them.

use std::collections::HashMap;
use std::sync::Arc;

use plexspaces_common::ActivationStrategy;
use plexspaces_facet::{Facet as _, VirtualActorLifecycleFacet as _};
use plexspaces_journaling::{
    virtual_actor_facet_to_lifecycle_facet, VirtualActorFacet, VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY,
};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Facet as ProtoFacet};
use tokio::sync::RwLock;

use super::activation::deliver_pending_messages;
use super::built_actor::{actor_behavior_kind, registered_visibility, SpawnInfo, SpawnServices};
use super::factory::{ActorFactoryImpl, FactoryError};
use crate::{ActorInstance, ActorRef, RequestContextExt, VirtualActorManager};

impl ActorFactoryImpl {
    /// Registers a virtual actor's metadata and either starts it or leaves it passivated.
    pub(super) async fn spawn_virtual(
        &self,
        services: &SpawnServices,
        actor: ActorInstance,
        info: SpawnInfo,
    ) -> Result<ActorRef, FactoryError> {
        // Before any metadata is bound, so a refused spawn leaves nothing in the manager.
        services
            .registry
            .ensure_actor_capacity_for(&info.scope, std::slice::from_ref(&info.id))
            .await?;
        let (strategy, facet_config) = virtual_facet_settings(&actor).await?;
        let starts_eagerly = matches!(
            strategy,
            ActivationStrategy::ActivationStrategyEager
                | ActivationStrategy::ActivationStrategyPrewarm
        );
        bind_virtual_metadata(&services.manager, &actor, &info, facet_config).await?;
        let visibility = registered_visibility(&services.manager, &info.scope, &info.id).await;

        if !starts_eagerly {
            // Lazy activation keeps only metadata in the registry and the virtual manager. The
            // running sender is created on the first tell/ask, so the returned reference routes
            // through the registry (which activates the actor) instead of binding to this
            // instance's mailbox, which is dropped here.
            let actor_ref = ActorRef::routed(
                info.id.clone(),
                info.scope.tenant_id().to_string(),
                info.scope.namespace().to_string(),
                Arc::clone(&services.registry),
                visibility,
            );
            drop(actor);
            services
                .registry
                .register_virtual_actor_index(&info.scope, info.id.clone(), info.actor_type.clone())
                .await?;
            return Ok(actor_ref);
        }

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %info.id, "Virtual actor with eager activation - starting immediately");
        }
        let (_actor, actor_ref) = self
            .start_registered_local_actor(
                actor,
                &info.id,
                &info.scope,
                &services.registry,
                &services.facet_manager,
                visibility,
            )
            .await?;
        services
            .manager
            .mark_activated(&info.scope, &info.id)
            .await
            .map_err(|e| format!("Failed to mark actor as activated: {}", e))?;
        // Messages queued before the actor was activated are delivered now.
        deliver_pending_messages(&services.manager, &info.scope, &info.id, &actor_ref).await;
        Ok(actor_ref)
    }
}

/// The activation strategy and the config of the actor's virtual actor facet.
async fn virtual_facet_settings(
    actor: &ActorInstance,
) -> Result<(ActivationStrategy, serde_json::Value), FactoryError> {
    let facets = actor.facets();
    let facets = facets.read().await;
    let facet = facets
        .get_facet("virtual_actor")
        .ok_or("VirtualActorFacet not found in actor facets")?;
    let facet = facet.read().await;
    let virtual_facet = facet
        .as_any()
        .downcast_ref::<VirtualActorFacet>()
        .ok_or("Failed to downcast to VirtualActorFacet")?;
    Ok((
        virtual_facet.get_activation_strategy().await,
        virtual_facet.get_config(),
    ))
}

/// Records the actor in the virtual actor manager.
///
/// An instance that is not bound yet (first spawn, or a rebuild of an actor that was only
/// type-registered; `is_virtual` is true for a type registration alone, so the instance
/// metadata is what decides) is registered from scratch. An already bound instance only gets
/// its facet binding and scope refreshed: its args, facets and behavior kind are kept by the
/// manager's merge, so nothing is lost on reactivation.
async fn bind_virtual_metadata(
    manager: &VirtualActorManager,
    actor: &ActorInstance,
    info: &SpawnInfo,
    facet_config: serde_json::Value,
) -> Result<(), FactoryError> {
    // The manager's idle check reads the timeout from this facet, so it must carry the one the
    // actor was configured with, not a default.
    let lifecycle_facet = virtual_actor_facet_to_lifecycle_facet(
        VirtualActorFacet::with_shared_config(
            manager.share_facet_config(
                &info.scope,
                info.id.namespace(),
                &info.actor_type,
                facet_config,
            ),
            VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY,
        )
        .map_err(|e| FactoryError::Other(e.to_string()))?,
    );
    let facet = Arc::new(RwLock::new(lifecycle_facet));

    let instance_metadata = manager.get_metadata(&info.scope, &info.id).await;
    let needs_runtime_binding = instance_metadata
        .as_ref()
        .map(|metadata| metadata.facet.is_none())
        .unwrap_or(true);

    let (spec, failure) = if needs_runtime_binding {
        // The type-level spec supplies args and facets; a type known only through a named
        // definition has its spec on the primed instance instead.
        let existing_spec = manager
            .get_virtual_actor_type(&info.scope, info.id.namespace(), &info.actor_type)
            .await
            .map(|m| m.spec)
            .or_else(|| instance_metadata.as_ref().map(|m| m.spec.clone()));
        let behavior_kind = actor_behavior_kind(actor).await;
        let actor_facets = non_virtual_proto_facets(actor).await;
        (
            fresh_registration_spec(info, existing_spec.as_ref(), behavior_kind, actor_facets),
            "Failed to register virtual actor",
        )
    } else {
        (
            binding_update_spec(info, instance_metadata.as_ref().map(|m| &m.spec)),
            "Failed to update virtual actor metadata",
        )
    };
    manager
        .register(&info.scope, info.id.clone(), facet, spec)
        .await
        .map_err(|e| format!("{}: {}", failure, e).into())
}

/// The spec stored for a newly bound virtual actor.
///
/// The spec name comes from the type or definition spec (e.g. "ephemeral") so the init payload
/// carries the role the behavior registry matches; for named virtual actors the instance name
/// ("cart-1") differs from that role. Facets prefer the actor's own over the type's.
pub(super) fn fresh_registration_spec(
    info: &SpawnInfo,
    existing_spec: Option<&ActorSpawnSpec>,
    behavior_kind: Option<String>,
    actor_facets: Vec<ProtoFacet>,
) -> ActorSpawnSpec {
    let spec_name = existing_spec
        .and_then(|s| s.identity.as_ref())
        .map(|id| id.name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| info.id.name().to_string());
    let facets = if actor_facets.is_empty() {
        existing_spec.map(|s| s.facets.clone()).unwrap_or_default()
    } else {
        actor_facets
    };
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: spec_name,
            actor_type: info.actor_type.clone(),
        }),
        role: existing_spec.map(|s| s.role.clone()).unwrap_or_default(),
        namespace: info.scope.namespace().to_string(),
        tenant_id: info.scope.tenant_id().to_string(),
        visibility: existing_spec.map_or(info.visibility.clone() as i32, |s| s.visibility),
        behavior_kind: behavior_kind.unwrap_or_default(),
        args: existing_spec.map(|s| s.args.clone()).unwrap_or_default(),
        facets,
        labels: info.labels.clone(),
        config: info.config.clone(),
        ..Default::default()
    }
}

/// The spec for refreshing an already bound instance: empty `behavior_kind`, `args` and
/// `facets` are filled from the existing instance and type specs by the manager's merge.
pub(super) fn binding_update_spec(
    info: &SpawnInfo,
    instance_spec: Option<&ActorSpawnSpec>,
) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: info.id.name().to_string(),
            actor_type: info.actor_type.clone(),
        }),
        role: instance_spec.map(|s| s.role.clone()).unwrap_or_default(),
        namespace: info.scope.namespace().to_string(),
        tenant_id: info.scope.tenant_id().to_string(),
        visibility: instance_spec.map(|s| s.visibility).unwrap_or_default(),
        behavior_kind: String::new(),
        args: HashMap::new(),
        facets: Vec::new(),
        labels: info.labels.clone(),
        config: info.config.clone(),
        ..Default::default()
    }
}

/// The actor's attached facets as proto facets, so facets such as timers survive
/// passivation. The virtual actor facet (recreated on activation) and the durability facet
/// (restored from the journal) are not captured.
async fn non_virtual_proto_facets(actor: &ActorInstance) -> Vec<ProtoFacet> {
    let facets = actor.facets().clone();
    let facets = facets.read().await;
    let stored_metadata = facets.get_metadata();
    let mut captured = Vec::new();
    for facet_arc in facets.get_all_facets() {
        let facet = facet_arc.read().await;
        let facet_type = facet.facet_type().to_string();
        if facet_type == "virtual_actor" || facet_type == "durability" {
            continue;
        }
        let config = match stored_metadata.get(facet_type.as_str()) {
            Some(metadata) => metadata.config.clone(),
            None => facet.get_config(),
        };
        captured.push(ProtoFacet {
            r#type: facet_type,
            config: facet_config_to_strings(config),
            priority: 0,
            state: HashMap::new(),
            metadata: None,
        });
    }
    captured
}

/// Flattens a JSON facet config into the string map of the proto facet: strings stay as they
/// are, other values are rendered as JSON, and a non-object config is empty.
pub(super) fn facet_config_to_strings(config: serde_json::Value) -> HashMap<String, String> {
    match config {
        serde_json::Value::Object(map) => map
            .into_iter()
            .map(|(key, value)| {
                let value = match value {
                    serde_json::Value::String(s) => s,
                    other => other.to_string(),
                };
                (key, value)
            })
            .collect(),
        _ => HashMap::new(),
    }
}
