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

//! Spawning an already built `ActorInstance`: adopting it into this node, announcing it, and
//! starting it (or handing it to the virtual actor path).

use std::collections::HashMap;
use std::sync::Arc;

use plexspaces_facet::{Facet, FacetManager};
use plexspaces_proto::actor::v1::{ActorConfig, ActorVisibility};
use plexspaces_proto::actor_lifecycle_event::EventType;
use plexspaces_proto::v1::actor::{ActorActivated, ActorCreated, ActorStarting};

use super::factory::{ActorFactoryImpl, FactoryError};
use crate::actor_registry::{lifecycle_event, WatchedActor};
use crate::{
    ActorContext, ActorId, ActorInstance, ActorRef, ActorRegistry, ActorState, RequestContext,
    RequestContextExt, VirtualActorManager,
};

/// The node services a spawn needs, resolved once.
pub(super) struct SpawnServices {
    pub(super) registry: Arc<ActorRegistry>,
    pub(super) manager: Arc<VirtualActorManager>,
    pub(super) facet_manager: Arc<FacetManager>,
}

/// What identifies and parameterizes an adopted actor, separate from the instance itself.
pub(super) struct SpawnInfo {
    /// Node-qualified actor id.
    pub(super) id: ActorId,
    /// The actor's tenant and namespace.
    pub(super) scope: RequestContext,
    /// Type used for behavior lookup and the type index.
    pub(super) actor_type: String,
    /// Labels from the spawn spec.
    pub(super) labels: HashMap<String, String>,
    /// Visibility the spawner asked for; a virtual actor's registered metadata takes precedence.
    pub(super) visibility: ActorVisibility,
    /// The actor's resource configuration.
    pub(super) config: Option<ActorConfig>,
}

impl ActorFactoryImpl {
    /// Spawns a built actor and returns its reference. Shared by `spawn_actor` and the typed
    /// spawn helpers.
    ///
    /// `ctx` is the actor's scope: its tenant and namespace become the actor's context,
    /// registry registration and metric labels, so callers that resolve a spawn spec pass the
    /// resolved scope, not the raw caller context. It must carry a tenant.
    ///
    /// `facets` are attached after the actor id is normalized to this node and the real
    /// context (tenant, namespace) is installed, so facets never see the builder's
    /// placeholders.
    pub async fn spawn_built_actor_impl(
        &self,
        ctx: &RequestContext,
        actor: Arc<ActorInstance>,
        actor_type: String,
        labels: HashMap<String, String>,
        visibility: ActorVisibility,
        facets: Vec<Box<dyn Facet>>,
    ) -> Result<ActorRef, FactoryError> {
        if ctx.tenant_id().is_empty() {
            return Err("Tenant isolation violation: spawning an actor requires a tenant".into());
        }
        let actor_type = resolve_actor_type(&actor, actor_type).await;
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %actor.id(), actor_type = ?actor_type, "Spawning built actor");
        }
        let actor = Arc::try_unwrap(actor)
            .map_err(|_| "Actor Arc has multiple references - cannot unwrap")?;

        let services = SpawnServices {
            registry: self.actor_registry().await?,
            manager: self.virtual_actor_manager().await?,
            facet_manager: self.facet_manager().await?,
        };
        let local_node_id = services.registry.local_node_id();
        let (actor, info) = self
            .adopt_actor(actor, ctx, local_node_id, actor_type, labels, visibility, facets)
            .await?;

        announce_spawn(&services.registry, &info);

        if actor
            .list_facets()
            .await
            .contains(&"virtual_actor".to_string())
        {
            return self.spawn_virtual(&services, actor, info).await;
        }

        let visibility = info.visibility;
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
        Ok(actor_ref)
    }

    /// Adopts a built actor into this node.
    ///
    /// The actor id is normalized to the local node (builders use a placeholder node id), the
    /// actor gets a context with the resolved tenant and namespace and this factory's locator,
    /// and only then are the facets attached: a facet reads the actor id, tenant and namespace
    /// when it is attached (durability keys its journal by them, reminders address the actor by
    /// them), so they must be the real ones.
    async fn adopt_actor(
        &self,
        actor: ActorInstance,
        ctx: &RequestContext,
        local_node_id: &str,
        actor_type: String,
        labels: HashMap<String, String>,
        visibility: ActorVisibility,
        facets: Vec<Box<dyn Facet>>,
    ) -> Result<(ActorInstance, SpawnInfo), FactoryError> {
        let actor_id = normalize_actor_id(actor.id(), local_node_id)?;
        let config = actor.context().config.clone();
        let context = ActorContext::new(
            local_node_id.to_string(),
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
            self.service_locator.clone(),
            config.clone(),
        );
        let actor = actor.rebind(actor_id.clone(), context);

        let has_facets = !facets.is_empty();
        for facet in facets {
            actor
                .attach_facet(facet)
                .await
                .map_err(|e| format!("Failed to attach facet: {}", e))?;
        }
        if has_facets {
            debug_log_attached_facets(&actor, &actor_id).await;
        }

        // tenant-source: the spawning caller's tenant and namespace, recorded as the actor's scope.
        let info = SpawnInfo {
            id: actor_id,
            scope: RequestContext::new_without_auth(
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
            ),
            actor_type,
            labels,
            visibility,
            config: config.as_deref().cloned(),
        };
        Ok((actor, info))
    }

    /// Starts the actor, registers it, creates its reference and arms the termination watcher.
    pub(super) async fn start_registered_local_actor(
        &self,
        mut actor: ActorInstance,
        actor_id: &ActorId,
        ctx: &RequestContext,
        registry: &Arc<ActorRegistry>,
        facet_manager: &Arc<FacetManager>,
        spawn_visibility: ActorVisibility,
    ) -> Result<(Arc<ActorInstance>, ActorRef), FactoryError> {
        let facets = actor.facets().clone();
        let mailbox = actor.mailbox().clone();

        let join_handle = start_active(&mut actor, actor_id).await?;

        let actor = Arc::new(actor);
        facet_manager
            .store_facets(
                ctx.tenant_id(),
                actor_id.namespace(),
                actor_id.to_string(),
                facets,
            )
            .await;
        if let Err(refusal) = actor
            .register_started(registry, spawn_visibility.clone())
            .await
        {
            facet_manager
                .remove_facets(ctx.tenant_id(), actor_id.namespace(), actor_id.to_string())
                .await;
            return Err(refusal.into());
        }

        let actor_ref = ActorRef::local(
            actor_id.clone(),
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
            mailbox,
            Arc::clone(registry),
            spawn_visibility,
        );
        registry.publish_lifecycle_event(lifecycle_event(
            ctx.tenant_id(),
            actor_id,
            EventType::Activated(ActorActivated {}),
        ));
        registry
            .watch_actor_termination(WatchedActor {
                scope: ctx.clone(),
                actor_id: actor_id.clone(),
                join_handle,
                exit_reason: actor.exit_reason(),
            })
            .await;
        tracing::info!(
            actor_id = %actor_id,
            tenant_id = %ctx.tenant_id(),
            "Actor spawned"
        );
        Ok((actor, actor_ref))
    }
}

/// Starts the actor and checks that it reached `Active`; an actor whose `init()` fails is never
/// registered.
async fn start_active(
    actor: &mut ActorInstance,
    actor_id: &ActorId,
) -> Result<tokio::task::JoinHandle<()>, FactoryError> {
    let join_handle = actor.start().await.map_err(|e| {
        tracing::warn!(
            actor_id = %actor_id,
            error = %e,
            "Actor start() failed (init() error) - actor not registered"
        );
        format!("Failed to start actor: {}", e)
    })?;
    let state_after_start = actor.state().await;
    if state_after_start != ActorState::ActorStateActive {
        return Err(format!(
            "Actor {} did not reach Active state after start(), current state: {:?}",
            actor_id, state_after_start
        )
        .into());
    }
    Ok(join_handle)
}

/// Counts the spawn and publishes the `Created` and `Starting` lifecycle events.
fn announce_spawn(registry: &ActorRegistry, info: &SpawnInfo) {
    for event in [
        EventType::Created(ActorCreated {}),
        EventType::Starting(ActorStarting {}),
    ] {
        registry.publish_lifecycle_event(lifecycle_event(info.scope.tenant_id(), &info.id, event));
    }
}

/// The type to register the actor under: the caller's, else the behavior's slug.
async fn resolve_actor_type(actor: &ActorInstance, actor_type: String) -> String {
    if !actor_type.is_empty() {
        return actor_type;
    }
    let behavior = actor.behavior().read().await;
    behavior.behavior_type().actor_type_slug().into_owned()
}

/// Qualifies `raw` with the local node id.
///
/// Builders give actors a placeholder node id; any id naming another node is moved to this one
/// so every registered actor has a fully-qualified canonical identity.
pub(super) fn normalize_actor_id(
    raw: &ActorId,
    local_node_id: &str,
) -> Result<ActorId, FactoryError> {
    if raw.node_id() == local_node_id {
        return Ok(raw.clone());
    }
    raw.with_node_id(local_node_id)
        .map_err(|e| format!("Failed to normalize actor_id to local node: {}", e).into())
}

/// The visibility a spec asks for; an unset or unknown value means public.
pub(crate) fn spec_visibility(raw: i32) -> ActorVisibility {
    match ActorVisibility::try_from(raw) {
        Ok(ActorVisibility::ActorVisibilityUnspecified) | Err(_) => {
            ActorVisibility::ActorVisibilityPublic
        }
        Ok(visibility) => visibility,
    }
}

/// The visibility recorded for the actor in the virtual actor manager, defaulting to public.
pub(super) async fn registered_visibility(
    manager: &VirtualActorManager,
    ctx: &RequestContext,
    actor_id: &ActorId,
) -> ActorVisibility {
    manager
        .get_metadata(ctx, actor_id)
        .await
        .and_then(|m| ActorVisibility::try_from(m.spec.visibility).ok())
        .unwrap_or(ActorVisibility::ActorVisibilityPublic)
}

/// The behavior kind of `actor` as recorded in virtual actor metadata.
pub(super) async fn actor_behavior_kind(actor: &ActorInstance) -> Option<String> {
    let behavior = actor.behavior().read().await;
    Some(match behavior.behavior_kind() {
        crate::BehaviorType::GenServer => "GenServer".to_string(),
        crate::BehaviorType::GenEvent => "GenEvent".to_string(),
        crate::BehaviorType::GenStateMachine => "GenStateMachine".to_string(),
        crate::BehaviorType::Workflow => "Workflow".to_string(),
        crate::BehaviorType::Custom(value) => value,
    })
}

/// Single DEBUG line after facets attach; includes mailbox stats when durability is present.
async fn debug_log_attached_facets(actor: &ActorInstance, actor_id: &ActorId) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let attached = actor.facets().read().await.list_facets();
    if attached.is_empty() {
        return;
    }
    let facet_str = attached.join(", ");
    if attached.iter().any(|t| t == "durability") {
        let st = actor.mailbox().get_stats();
        tracing::debug!(
            actor_id = %actor_id,
            facets = %facet_str,
            mailbox_backend = %st.backend_type,
            mailbox_is_durable = st.is_durable,
            mailbox_size = st.total_size(),
            "Attached facets"
        );
    } else {
        tracing::debug!(actor_id = %actor_id, facets = %facet_str, "Attached facets");
    }
}
