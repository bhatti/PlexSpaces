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

//! Reactivation of a passivated virtual actor from its stored metadata.
//!
//! Virtual actors stay addressable while passivated; activation rebuilds the actor from the
//! spawn spec kept in the `VirtualActorManager`, recreates its facets, and then delivers the
//! messages that were queued while it was down.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_common::virtual_actor_config::{format_duration, DEFAULT_IDLE_TIMEOUT_SECONDS};
use plexspaces_common::ActivationStrategy;
use plexspaces_facet::Facet;
use plexspaces_journaling::{VirtualActorFacet, VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;

use super::factory::{ActorFactoryImpl, FactoryError};
use crate::{
    ActorFactory, ActorId, MessageSender, RequestContext, RequestContextExt, VirtualActorManager,
    VirtualActorMetadata,
};

impl ActorFactoryImpl {
    /// Activates `actor_id` if it is a passivated virtual actor on this node.
    ///
    /// An already-active actor is left alone (its message loop stamps its access time). Before
    /// spawning, the per-type pool limit is enforced by evicting least recently used actors.
    pub(super) async fn activate_virtual(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        let registry = self.actor_registry().await?;
        let manager = self.virtual_actor_manager().await?;

        let local_node_id = registry.local_node_id();
        if !actor_id.is_on_node(local_node_id) {
            return Err(format!(
                "Virtual actor '{}' targets node '{}' but activation only occurs on local node '{}'",
                actor_id,
                actor_id.node_id(),
                local_node_id
            )
            .into());
        }
        if !manager.is_virtual(ctx, actor_id).await {
            return Err(format!("Actor {} is not a virtual actor", actor_id).into());
        }
        if manager.is_active(ctx, actor_id).await {
            return Ok(());
        }

        self.evict_for_pool_limit(ctx, &manager, actor_id).await?;

        let metadata = rebuild_metadata(ctx, &manager, actor_id).await?;
        let actor_type = rebuild_actor_type(actor_id, &metadata);
        let facets = self.recreate_facets(ctx, actor_id, &metadata).await?;
        let spec = rebuild_spec(actor_id, &actor_type, &metadata);
        // The rebuilt actor lives in the caller's tenant; `metadata` came from that tenant's
        // registrations, and the spawn refuses a spec that names any other tenant.
        // tenant-source: the caller's verified tenant and the namespace of the stored spec.
        let spawn_ctx = RequestContext::new_without_auth(
            ctx.tenant_id().to_string(),
            metadata.spec.namespace.clone(),
        );

        let sender = self
            .spawn_rebuilt(
                &spawn_ctx,
                actor_id,
                &actor_type,
                &metadata.spec.namespace,
                &spec,
                facets,
            )
            .await?;

        // The rebuilt actor runs under an eager facet, so it is active now.
        manager
            .mark_activated(ctx, actor_id)
            .await
            .map_err(|e| format!("Failed to mark actor as activated: {}", e))?;
        deliver_pending_messages(&manager, ctx, actor_id, sender.as_ref()).await;
        Ok(())
    }

    /// Evicts least recently used actors of the same type when the pool limit is reached.
    async fn evict_for_pool_limit(
        &self,
        ctx: &RequestContext,
        manager: &VirtualActorManager,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        let evicted = manager.evict_lru_if_needed(ctx, actor_id, Some(self)).await;
        if !evicted.is_empty() && tracing::enabled!(tracing::Level::INFO) {
            tracing::info!(
                actor_type = %actor_id.actor_type(),
                evicted_count = evicted.len(),
                "LRU-evicted virtual actors to stay under the per-type pool limit"
            );
        }
        Ok(())
    }

    /// Recreates the facets a rebuilt actor needs.
    ///
    /// Non-virtual facets come from the stored facet config and from the metadata of the facets
    /// the previous incarnation had in the `FacetManager` (an explicit stop removes the live
    /// facets, but their metadata survives). The virtual actor facet is always recreated with
    /// the eager strategy so the actor starts running immediately; the strategy stored in the
    /// metadata, which drives LRU eviction, is unaffected.
    async fn recreate_facets(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        metadata: &VirtualActorMetadata,
    ) -> Result<Vec<Box<dyn Facet>>, FactoryError> {
        let facet_registry = self
            .service_locator
            .get_facet_registry()
            .await
            .map(|wrapper| wrapper.inner_clone());
        let mut facets: Vec<Box<dyn Facet>> = Vec::new();

        if let Some(facet_config) = metadata.facet_config() {
            match &facet_registry {
                Some(registry) => {
                    let recreated =
                        plexspaces_facet::create_facets_from_config(&facet_config, registry).await;
                    facets.extend(
                        recreated
                            .into_iter()
                            .filter(|f| f.facet_type() != "virtual_actor"),
                    );
                }
                None => tracing::debug!(
                    actor_id = %actor_id,
                    "FacetRegistry not available - non-virtual facets will not be recreated"
                ),
            }
        }

        facets.push(eager_virtual_actor_facet(metadata).await?);
        self.recreate_previous_facets(ctx, actor_id, facet_registry.as_deref(), &mut facets)
            .await?;
        Ok(facets)
    }

    /// Recreates the facets recorded for `actor_id` in the `FacetManager` (except the virtual
    /// actor facet, which the caller recreates) from their stored metadata.
    async fn recreate_previous_facets(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        facet_registry: Option<&plexspaces_facet::FacetRegistry>,
        facets: &mut Vec<Box<dyn Facet>>,
    ) -> Result<(), FactoryError> {
        let facet_manager = self.facet_manager().await?;
        let Some(stored) = facet_manager
            .get_facets(ctx.tenant_id(), actor_id.namespace(), actor_id.to_string())
            .await
        else {
            return Ok(());
        };
        let stored = stored.read().await;
        let stored_metadata = stored.get_metadata();

        for facet_arc in stored.get_all_facets() {
            let facet = facet_arc.read().await;
            let facet_type = facet.facet_type();
            if facet_type == "virtual_actor" {
                continue;
            }
            let Some(facet_metadata) = stored_metadata.get(facet_type) else {
                continue;
            };
            let Some(registry) = facet_registry else {
                tracing::warn!(
                    actor_id = %actor_id,
                    facet_type = %facet_type,
                    "FacetRegistry not available - cannot recreate stored facet"
                );
                continue;
            };
            match registry
                .create_facet(facet_type, facet_metadata.config.clone())
                .await
            {
                Ok(new_facet) => facets.push(new_facet),
                Err(e) => tracing::warn!(
                    actor_id = %actor_id,
                    facet_type = %facet_type,
                    error = %e,
                    "Failed to recreate facet from stored metadata"
                ),
            }
        }
        Ok(())
    }

    /// Spawns the rebuilt actor, explaining a missing behavior registration.
    async fn spawn_rebuilt(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
        namespace: &str,
        spec: &ActorSpawnSpec,
        facets: Vec<Box<dyn Facet>>,
    ) -> Result<Arc<dyn MessageSender>, FactoryError> {
        match self.spawn_actor(ctx, spec, facets).await {
            Ok(sender) => Ok(sender),
            Err(e) => Err(self
                .explain_rebuild_failure(ctx, actor_id, actor_type, namespace, e.to_string())
                .await
                .into()),
        }
    }

    /// Builds the error for a failed rebuild. A missing behavior usually means the owning
    /// application is not started (behaviors are registered during application start), so the
    /// message names what to check.
    async fn explain_rebuild_failure(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        actor_type: &str,
        namespace: &str,
        error_msg: String,
    ) -> String {
        if !(error_msg.contains("BehaviorRegistry") || error_msg.contains("Register the behavior"))
        {
            return format!(
                "Failed to rebuild suspended actor {}: {}",
                actor_id, error_msg
            );
        }
        // The namespace of an application's actors is the application's name; only the
        // applications of the rebuilding tenant count.
        let Some(app_manager) = self.service_locator.application_manager().await else {
            return format!(
                "Failed to rebuild suspended actor {}: {}. ApplicationManager not available.",
                actor_id, error_msg
            );
        };
        if app_manager
            .list_applications(ctx)
            .await
            .contains(&namespace.to_string())
        {
            format!(
                "Failed to rebuild suspended actor {}: {}. Behavior '{}' is not registered in BehaviorRegistry. Ensure the application '{}' has been started (behaviors are registered during application start()).",
                actor_id, error_msg, actor_type, namespace
            )
        } else {
            format!(
                "Failed to rebuild suspended actor {}: {}. Application '{}' not found.",
                actor_id, error_msg, namespace
            )
        }
    }
}

/// The metadata a rebuild starts from: the instance's own, else its type's.
///
/// The type registry is keyed by the actor type, the second segment of the canonical id
/// `name//actor_type::ns@node`; that is distinct from the behavior kind (`GenServer`, ...).
async fn rebuild_metadata(
    ctx: &RequestContext,
    manager: &VirtualActorManager,
    actor_id: &ActorId,
) -> Result<VirtualActorMetadata, FactoryError> {
    let actor_type = actor_id.actor_type();
    let metadata = match manager.get_metadata(ctx, actor_id).await {
        Some(instance_metadata) => instance_metadata,
        None => manager
            .get_virtual_actor_type(ctx, actor_id.namespace(), actor_type)
            .await
            .ok_or_else(|| {
                format!(
                    "Virtual actor {} not found - cannot activate. Actor was suspended but metadata is missing from VirtualActorManager. Tried instance-level (actor_id) and type-level (actor_type: {}) lookups.",
                    actor_id, actor_type
                )
            })?,
    };
    ensure_metadata_tenant(ctx, actor_id, &metadata)?;
    Ok(metadata)
}

/// Refuses to rebuild an actor from metadata registered for another tenant.
///
/// The manager looks metadata up by the caller's tenant, so a mismatch cannot happen through
/// it; the explicit check keeps cross-tenant activation impossible even if a lookup is ever
/// widened.
pub(super) fn ensure_metadata_tenant(
    ctx: &RequestContext,
    actor_id: &ActorId,
    metadata: &VirtualActorMetadata,
) -> Result<(), FactoryError> {
    let owner = metadata.tenant_id();
    if owner.is_empty() || owner == ctx.tenant_id() {
        return Ok(());
    }
    Err(format!(
        "Virtual actor {actor_id} belongs to another tenant than the caller's; activation refused"
    )
    .into())
}

/// The type used for behavior lookup: the id's, falling back to the metadata's.
pub(super) fn rebuild_actor_type(actor_id: &ActorId, metadata: &VirtualActorMetadata) -> String {
    if actor_id.actor_type().is_empty() {
        metadata.actor_type().to_string()
    } else {
        actor_id.actor_type().to_string()
    }
}

/// The spawn spec that rebuilds a passivated actor.
///
/// `identity.name` is the instance name so the spawn derives the same actor id; `role` carries
/// the declaration name that the behavior registry uses to pick among specs sharing a behavior.
/// Facets are passed separately (recreated), and the behavior kind is derived by the spawn.
pub(super) fn rebuild_spec(
    actor_id: &ActorId,
    actor_type: &str,
    metadata: &VirtualActorMetadata,
) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: actor_id.name().to_string(),
            actor_type: actor_type.to_string(),
        }),
        role: metadata.spec.role.clone(),
        namespace: metadata.spec.namespace.clone(),
        tenant_id: metadata.spec.tenant_id.clone(),
        visibility: metadata.spec.visibility,
        behavior_kind: String::new(),
        args: metadata.spec.args.clone(),
        facets: vec![],
        config: metadata.spec.config.clone(),
        labels: metadata.spec.labels.clone(),
        ..Default::default()
    }
}

/// A virtual actor facet with the eager strategy, keeping the stored idle timeout.
///
/// The timeout comes from the spec's virtual actor config, else from the lifecycle facet the
/// actor was bound with (the spec of a spawned actor does not carry its virtual actor facet, so
/// that binding is where the configured timeout survives passivation), else the default.
async fn eager_virtual_actor_facet(
    metadata: &VirtualActorMetadata,
) -> Result<Box<dyn Facet>, FactoryError> {
    let spec_timeout = metadata.facet_config().and_then(|config| {
        config
            .get("virtual_actor")
            .and_then(|v| v.get("idle_timeout"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });
    let idle_timeout = match (spec_timeout, &metadata.facet) {
        (Some(timeout), _) => timeout,
        // Milliseconds, so a sub-second timeout is not rounded down to zero.
        (None, Some(bound)) => format!(
            "{}ms",
            bound
                .read()
                .await
                .get_lifecycle_state()
                .await
                .idle_timeout
                .as_millis()
        ),
        (None, None) => format_duration(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECONDS)),
    };
    let config = serde_json::json!({
        "idle_timeout": idle_timeout,
        "activation_strategy": plexspaces_journaling::to_config_str(&ActivationStrategy::ActivationStrategyEager),
    });
    Ok(Box::new(
        VirtualActorFacet::new(config, VIRTUAL_ACTOR_FACET_DEFAULT_PRIORITY)
            .map_err(|e| FactoryError::Other(e.to_string()))?,
    ))
}

/// Delivers the messages queued while the actor was passivated or activating.
pub(super) async fn deliver_pending_messages(
    manager: &VirtualActorManager,
    ctx: &RequestContext,
    actor_id: &ActorId,
    sender: &dyn MessageSender,
) {
    let pending = manager.take_pending_messages(ctx, actor_id);
    if pending.is_empty() {
        return;
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(
            actor_id = %actor_id,
            pending_count = pending.len(),
            "Delivering queued messages to the activated virtual actor"
        );
    }
    for (message, pending_ctx) in pending {
        if let Err(e) = sender.tell(&pending_ctx, message).await {
            tracing::warn!(
                actor_id = %actor_id,
                error = %e,
                "Failed to deliver a queued message to the activated virtual actor"
            );
        }
    }
}
