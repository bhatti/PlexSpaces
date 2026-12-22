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

//! Spawning an actor from an `ActorSpawnSpec`: identity, behavior, mailbox, instance.

use std::sync::Arc;

use plexspaces_channel::mailbox::{mailbox_config_default, Mailbox, MailboxConfig};
use plexspaces_facet::Facet;
use plexspaces_proto::actor::v1::ActorSpawnSpec;

use super::factory::{ActorFactoryImpl, FactoryError};
use crate::behavior_factory::BehaviorFactory;
use crate::{
    Actor, ActorContext, ActorId, ActorInstance, MessageSender, RequestContext, RequestContextExt,
};

/// An actor built from a spawn spec, with the identity and scope it was built under.
struct SpecBuild {
    actor: ActorInstance,
    actor_id: ActorId,
    scope: RequestContext,
    namespace: String,
}

impl ActorFactoryImpl {
    /// Builds and starts the actor a spawn spec describes.
    ///
    /// The actor's behavior comes from the node's behavior registry (keyed by the spec's actor
    /// type, given the init payload derived from the spec). The tenant and namespace of the
    /// resulting actor come from the caller's scope, see [`Self::spawn_scope`].
    pub(super) async fn spawn_from_spec(
        &self,
        ctx: &RequestContext,
        spawn_spec: &ActorSpawnSpec,
        facets: Vec<Box<dyn Facet>>,
    ) -> Result<Arc<dyn MessageSender>, FactoryError> {
        let SpecBuild {
            actor,
            actor_id,
            scope,
            namespace,
        } = self.build_in_scope(ctx, spawn_spec).await?;
        let actor_type = actor_type_of(spawn_spec);
        let should_register = wants_object_registration(spawn_spec, &facets);
        let actor_ref = self
            .spawn_built_actor_impl(
                &scope,
                Arc::new(actor),
                actor_type.to_string(),
                spawn_spec.labels.clone(),
                facets,
            )
            .await?;

        if should_register {
            self.maybe_register_actor_in_object_registry(
                &scope,
                &actor_id,
                actor_type,
                &namespace,
                spawn_spec.enforce_unique_placement,
            )
            .await?;
        }
        Ok(Arc::new(actor_ref) as Arc<dyn MessageSender>)
    }

    /// Builds the unstarted actor a spawn spec describes: the same scope, capacity, behavior and
    /// mailbox steps as `Self::spawn_from_spec`, without starting or registering it.
    ///
    /// A supervisor calls this from a child's start function on every (re)start, so a spec tree
    /// gets its restarts without a second copy of the build rules. Facets are attached by the
    /// caller, after the actor id and context are final.
    pub async fn build_actor_from_spec(
        &self,
        ctx: &RequestContext,
        spawn_spec: &ActorSpawnSpec,
    ) -> Result<ActorInstance, FactoryError> {
        Ok(self.build_in_scope(ctx, spawn_spec).await?.actor)
    }

    /// The build half shared by `spawn_from_spec` and `build_actor_from_spec`.
    async fn build_in_scope(
        &self,
        ctx: &RequestContext,
        spawn_spec: &ActorSpawnSpec,
    ) -> Result<SpecBuild, FactoryError> {
        let registry = self.actor_registry().await?;
        let local_node_id = registry.local_node_id();
        let (actor_id, namespace) = resolve_spawn_identity(ctx, spawn_spec, local_node_id)?;

        // One scope for the mailbox, its keys and the channel. Checked before the behavior
        // exists, so another tenant's spec never instantiates one (possibly a WASM module);
        // rejected: checking after `create_behavior`, which ran that tenant's factory first.
        let scope = Self::spawn_scope(ctx, spawn_spec, &namespace)?;
        // Decision: a tenant at its cap fails here, before a behavior or mailbox exists; the
        // enforcement is the admission in registration (no spawn path can skip it).
        registry
            .ensure_actor_capacity_for(&scope, std::slice::from_ref(&actor_id))
            .await?;
        let behavior = self.create_behavior(&scope, spawn_spec, &actor_id).await?;
        let mailbox = self.create_mailbox(&scope, spawn_spec, &actor_id).await?;

        let context = ActorContext::new(
            local_node_id.to_string(),
            scope.tenant_id().to_string(),
            namespace.clone(),
            self.service_locator.clone(),
            spawn_spec.config.clone().map(Arc::new),
        );
        let actor = ActorInstance::new(actor_id.clone(), behavior, mailbox, context);
        Ok(SpecBuild {
            actor,
            actor_id,
            scope,
            namespace,
        })
    }

    /// Creates the actor's behavior through the behavior registry.
    ///
    /// The class is looked up in the spawn `scope` only, so a caller cannot reach a class another
    /// application registered in a different tenant or namespace (confused-deputy spawn).
    async fn create_behavior(
        &self,
        scope: &RequestContext,
        spawn_spec: &ActorSpawnSpec,
        actor_id: &ActorId,
    ) -> Result<Box<dyn Actor>, FactoryError> {
        let actor_type = actor_type_of(spawn_spec);
        let Some(behavior_registry) = self.service_locator.get_behavior_registry().await else {
            return Err(format!(
                "No BehaviorRegistry registered in ServiceLocator. Cannot create behavior for actor_type '{}'.",
                actor_type
            )
            .into());
        };
        // Deterministic from the spec and the actor id; no stale state.
        let init_payload = crate::wasm_init_payload(spawn_spec, actor_id);
        behavior_registry
            .create(scope, actor_type, &init_payload)
            .await
            .map_err(|e| match e {
                // Typed so a deploy tells the caller to fix the spec, not that the node failed.
                crate::BehaviorFactoryError::UnknownModule(class) => {
                    FactoryError::ClassNotRegistered(class)
                }
                other => FactoryError::Other(format!(
                    "Failed to create behavior for actor_type '{actor_type}': {other}"
                )),
            })
    }

    /// Creates the actor's mailbox, durable when the spec asks for persistence.
    ///
    /// A durable mailbox uses the channel from the node's `ChannelRepository`, and
    /// `Mailbox::new` rejects it unless it can persist and redeliver. A missing repository or an
    /// unusable channel is a configuration error, never a silent fall back to an in-memory
    /// mailbox. The mailbox deduplicates only when the spec opts in (`mailbox.idempotency`), through
    /// a store shared by the actors with the same configuration; only messages that carry an
    /// `idempotency_key` ever reach it.
    pub(super) async fn create_mailbox(
        &self,
        scope: &RequestContext,
        spawn_spec: &ActorSpawnSpec,
        actor_id: &ActorId,
    ) -> Result<(Mailbox, plexspaces_channel::mailbox::MailboxReceiver), FactoryError> {
        let injected_channel: Option<Arc<dyn plexspaces_channel::Channel>> =
            if wants_durable_mailbox(spawn_spec) {
                let repo = self
                    .channel_repository
                    .as_ref()
                    .ok_or_else(|| {
                        format!(
                            "actor '{actor_id}' sets enable_persistence but no ChannelRepository is registered; \
                             a durable mailbox needs one"
                        )
                    })?;
                let channel = repo
                    .get_or_create(scope, actor_id.as_ref())
                    .await
                    .map_err(|e| {
                        format!("Failed to open the durable channel for actor '{actor_id}': {e}")
                    })?;
                Some(channel)
            } else {
                None
            };

        let mailbox_config = mailbox_config_for(spawn_spec);
        let idempotency_store = self
            .idempotency
            .get(mailbox_config.idempotency.as_ref())
            .await
            .map_err(|e| format!("Invalid idempotency config for actor '{actor_id}': {e}"))?;
        Mailbox::new(
            mailbox_config,
            format!("mailbox_{}", actor_id),
            scope.tenant_id().to_string(),
            scope.namespace().to_string(),
            idempotency_store,
            injected_channel,
        )
        .await
        .map_err(|e| format!("Failed to create mailbox for actor '{actor_id}': {e}").into())
    }
}

/// The spec's actor type, empty when the spec has no identity.
fn actor_type_of(spawn_spec: &ActorSpawnSpec) -> &str {
    spawn_spec
        .identity
        .as_ref()
        .map(|id| id.actor_type.as_str())
        .unwrap_or("")
}

/// The actor id and namespace a spec spawns under.
///
/// The namespace is the spec's, falling back to the caller's. An actor without a name gets a
/// ULID so every actor has a stable unique identity.
pub(super) fn resolve_spawn_identity(
    ctx: &RequestContext,
    spawn_spec: &ActorSpawnSpec,
    local_node_id: &str,
) -> Result<(ActorId, String), FactoryError> {
    let name = spawn_spec
        .identity
        .as_ref()
        .map(|id| id.name.as_str())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| ulid::Ulid::new().to_string());
    let namespace = if spawn_spec.namespace.is_empty() {
        ctx.namespace().to_string()
    } else {
        spawn_spec.namespace.clone()
    };
    let actor_id = ActorId::new(&name, actor_type_of(spawn_spec), &namespace, local_node_id)
        .map_err(|e| format!("Failed to build ActorId from spec: {}", e))?;
    Ok((actor_id, namespace))
}

/// The mailbox configuration a spec asks for.
///
/// Starts from `config.mailbox` when set (otherwise the defaults). The capacity is that of
/// `mailbox.capacity` if set, else the `max_mailbox_size` shorthand, else the default. Idempotency
/// stays whatever `mailbox.idempotency` says: unset means no deduplication.
pub(super) fn mailbox_config_for(spawn_spec: &ActorSpawnSpec) -> MailboxConfig {
    let actor_config = spawn_spec.config.as_ref();
    let defaults = mailbox_config_default();
    let mut config = actor_config
        .and_then(|c| c.mailbox.clone())
        .unwrap_or_else(|| MailboxConfig {
            capacity: 0,
            ..defaults.clone()
        });
    if config.capacity == 0 {
        config.capacity = actor_config
            .map(|c| c.max_mailbox_size)
            .filter(|&size| size > 0)
            .unwrap_or(defaults.capacity);
    }
    config
}

/// Whether the spec asks for a durable (persisted) mailbox.
pub(super) fn wants_durable_mailbox(spawn_spec: &ActorSpawnSpec) -> bool {
    spawn_spec
        .config
        .as_ref()
        .map(|c| c.enable_persistence)
        .unwrap_or(false)
}

/// Whether the spawned actor is announced in the object registry: when the spec asks, and for
/// durable virtual actors, which must be findable across nodes.
pub(super) fn wants_object_registration(
    spawn_spec: &ActorSpawnSpec,
    facets: &[Box<dyn Facet>],
) -> bool {
    let has = |facet_type: &str| facets.iter().any(|f| f.facet_type() == facet_type);
    spawn_spec.register_in_object_registry || (has("virtual_actor") && has("durability"))
}
