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

//! Stopping an actor on request, with tenant and namespace validation.

use plexspaces_proto::actor_lifecycle_event::EventType;
use plexspaces_proto::v1::actor::{ActorDeactivated, ActorDeactivating};

use super::factory::{ActorFactoryImpl, FactoryError};
use super::scope::StopTarget;
use crate::actor_registry::lifecycle_event;
use crate::virtual_actor_manager::{ActivationAttempt, ActivationGuard, ACTIVATION_WAIT_TIMEOUT};
use crate::{ActorId, ActorRegistry, ExitReason, RequestContext, RequestContextExt};

/// Reason recorded on the lifecycle events of an explicit stop.
const MANUAL_STOP: &str = "manual_stop";

/// Times a stop waits for the activation guard of a virtual actor and tries again before it
/// gives up; every round waits for a different holder to finish.
const MAX_GUARD_ROUNDS: usize = 8;

impl ActorFactoryImpl {
    /// Stops `actor_id` after checking that the caller may access it.
    ///
    /// The caller's tenant and namespace must match the actor's stored ones (see
    /// [`Self::validate_actor_scope`]), which prevents cross-tenant access. The system scope
    /// (admin, no tenant) stops the actor in the one tenant that has it; an id that exists in
    /// several tenants is refused rather than guessed, and an id that no tenant has is already
    /// stopped.
    ///
    /// The actor's loop is stopped before it is unregistered, so the instance never disappears
    /// from the registry while its message loop still runs. While the explicit stop runs, the
    /// termination watcher is told to stay out (the stop does the cleanup itself).
    pub(super) async fn stop_actor_impl(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        let registry = self.actor_registry().await?;
        if !ctx.is_system_admin() {
            return self.stop_in_scope(&registry, ctx, actor_id).await;
        }
        match registry.tenants_of(actor_id).await.as_slice() {
            [] => Ok(()),
            [tenant] => {
                // system-scope: the system caller stops the one tenant that owns this actor id.
                let scope = RequestContext::new_without_auth(
                    tenant.clone(),
                    actor_id.namespace().to_string(),
                );
                self.stop_in_scope(&registry, &scope, actor_id).await
            }
            tenants => Err(format!(
                "Actor '{actor_id}' exists in {} tenants; stop it with a tenant scope",
                tenants.len()
            )
            .into()),
        }
    }

    /// Stops `actor_id` in the tenant of `ctx` (see [`Self::stop_actor_impl`]).
    async fn stop_in_scope(
        &self,
        registry: &ActorRegistry,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        let local_node_id = registry.local_node_id();

        let StopTarget { namespace, running } = self
            .resolve_actor_stop_scope(registry, actor_id, ctx)
            .await?;
        if actor_id.node_id() != local_node_id {
            return Err(format!("Actor not found or not local: {}", actor_id).into());
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %actor_id, node_id = %local_node_id, namespace = %namespace, "Stopping actor");
        }

        // Held until the deactivation below is done: a sender refused by the draining
        // incarnation activates the next one only after this stop released the guard, so the
        // old stopper can never mark the new incarnation's facet deactivated.
        let _activation = self.hold_activation(ctx, actor_id).await?;

        // Nothing was running when only the registration of a virtual actor is left (it
        // crashed or was passivated), so there is no deactivation to announce.
        if running {
            registry.publish_lifecycle_event(lifecycle_event(
                ctx.tenant_id(),
                actor_id,
                EventType::Deactivating(ActorDeactivating {
                    reason: MANUAL_STOP.to_string(),
                }),
            ));
        }
        self.halt_instance(registry, ctx, actor_id).await;
        self.deactivate_virtual_actor(ctx, actor_id).await;

        if running {
            registry.publish_lifecycle_event(lifecycle_event(
                ctx.tenant_id(),
                actor_id,
                EventType::Deactivated(ActorDeactivated {
                    reason: MANUAL_STOP.to_string(),
                }),
            ));
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %actor_id, node_id = %local_node_id, namespace = %namespace, "Actor stopped successfully");
        }
        Ok(())
    }

    /// Takes the activation guard of `actor_id` if it is a virtual actor, so nobody activates
    /// a new incarnation while this stop tears the old one down. An activation or another
    /// stop that is in flight is waited for (bounded by `ACTIVATION_WAIT_TIMEOUT`), then the
    /// guard is taken. Other actors have no activation to guard against.
    async fn hold_activation(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<Option<ActivationGuard>, FactoryError> {
        let Some(manager) = self.service_locator.virtual_actor_manager().await else {
            return Ok(None);
        };
        if !manager.is_virtual(ctx, actor_id).await {
            return Ok(None);
        }
        for _ in 0..MAX_GUARD_ROUNDS {
            match manager.try_acquire_activation(ctx, actor_id) {
                ActivationAttempt::Winner(guard) => return Ok(Some(guard)),
                ActivationAttempt::InFlight(wait) => wait
                    .wait(ACTIVATION_WAIT_TIMEOUT)
                    .await
                    .map_err(|e| FactoryError::Other(e.to_string()))?,
            }
        }
        Err(
            format!("Actor '{actor_id}' keeps being activated or stopped by others; stop not done")
                .into(),
        )
    }

    /// Stops the running instance, if any, and completes the teardown.
    ///
    /// The loop is stopped before the actor leaves the registry, so the instance never
    /// disappears while its message loop still runs. Stopping the registered runtime handle
    /// signals the loop, runs terminate and detaches the facets; the termination watcher then
    /// runs the one teardown (unregister, object registry, DOWN/EXIT) with the reason announced
    /// here, and this waits for it.
    async fn halt_instance(
        &self,
        registry: &ActorRegistry,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) {
        let ticket = registry.request_stop(ctx, actor_id, ExitReason::Shutdown);
        if let Some(instance) = registry.get_actor_instance(ctx, actor_id).await {
            if let Err(e) = instance.stop_actor().await {
                tracing::warn!(
                    actor_id = %actor_id,
                    error = %e,
                    "Failed to stop actor (continuing with teardown)"
                );
            }
        }
        registry
            .complete_stop(ctx, actor_id, ticket, ExitReason::Shutdown)
            .await;
    }

    /// For a virtual actor, marks its facet deactivated and drops it from LRU tracking. Its
    /// metadata stays, so it remains addressable.
    async fn deactivate_virtual_actor(&self, ctx: &RequestContext, actor_id: &ActorId) {
        let Some(manager) = self.service_locator.virtual_actor_manager().await else {
            return;
        };
        if !manager.is_virtual(ctx, actor_id).await {
            return;
        }
        if let Ok(facet_arc) = manager.get_facet(ctx, actor_id).await {
            facet_arc.write().await.mark_deactivated().await;
        }
        manager.remove_from_active_tracking(ctx, actor_id).await;
    }
}
