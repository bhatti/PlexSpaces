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

//! Actor termination: DOWN to monitors, EXIT propagation to links, cleanup.

use std::sync::Arc;

use super::{ActorRegistry, ActorRegistryError};
use crate::actor_monitor::{
    create_down_message, create_exit_message, exit_reason_to_string, MonitorLink,
};
use crate::object_registry::ObjectRegistryError;
use plexspaces_proto::object_registry::v1::ObjectType;
use crate::{ActorId, ExitReason, MessageSender, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// The one teardown of a local actor that has stopped, whatever the cause.
    ///
    /// Unregisters the instance (when `expected` is given, only if it is still the registered
    /// one: a replacement under the same id is never touched), unregisters it from the object
    /// registry, then notifies monitors and links ([`Self::handle_actor_termination`]). The
    /// unregistration comes first, so a monitor that restarts the actor on DOWN finds the id free.
    /// Also drops a virtual actor from the manager's eviction tracking. Idempotent: a second run
    /// finds no monitors or links to notify.
    pub(crate) async fn teardown_actor(
        &self,
        scope: &RequestContext,
        actor_id: &ActorId,
        expected: Option<&Arc<dyn MessageSender>>,
        reason: ExitReason,
    ) {
        if !self.remove_actor(scope, actor_id, expected).await {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    actor_id = %actor_id,
                    "Skipping teardown: the id now belongs to a newer instance"
                );
            }
            return;
        }
        // A virtual actor that stopped on its own (its owner stopped it, it crashed, its app was
        // undeployed) is no longer an eviction candidate; the explicit stop untracks too, this
        // covers every other cause. A no-op for an actor the manager does not track.
        if let Some(manager) = self.virtual_manager() {
            manager.remove_from_active_tracking(scope, actor_id).await;
        }
        self.unregister_from_object_registry(scope, actor_id).await;
        self.handle_actor_termination(scope, actor_id, reason).await;
    }

    /// Removes the actor's object registry entry. Not every actor is registered there, so
    /// "not found" is expected; other failures are logged.
    async fn unregister_from_object_registry(&self, scope: &RequestContext, actor_id: &ActorId) {
        // tenant-source: the dying actor's tenant (`scope`) and its own namespace.
        let ctx = RequestContext::new_without_auth(
            scope.tenant_id().to_string(),
            actor_id.namespace().to_string(),
        );
        match self
            .object_registry
            .unregister(&ctx, ObjectType::ObjectTypeActor, actor_id.as_ref())
            .await
        {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.downcast_ref::<ObjectRegistryError>(),
                    Some(ObjectRegistryError::ObjectNotFound(_))
                ) =>
            {
                if tracing::enabled!(tracing::Level::TRACE) {
                    tracing::trace!(actor_id = %actor_id, "Actor not in the object registry");
                }
            }
            Err(e) => tracing::warn!(
                actor_id = %actor_id,
                error = %e,
                "Failed to unregister actor from the object registry"
            ),
        }
    }

    /// Handle actor termination - notify monitors and propagate to links
    ///
    /// ## Purpose
    /// Comprehensive termination handler that:
    /// 1. Sends DOWN messages to all monitors
    /// 2. Propagates EXIT signals to all linked actors
    /// 3. Cleans up actor's link/monitor entries
    ///
    /// ## Erlang Semantics
    /// 1. Send DOWN to all monitors (informational, receiver continues)
    /// 2. Send EXIT to all linked actors:
    ///    - If linked actor traps exits: receives EXIT as message
    ///    - If linked actor doesn't trap: terminates with same reason
    /// 3. Normal/Shutdown exits don't propagate to links
    /// 4. Error/Killed exits propagate to links (cascading failure)
    ///
    /// ## Arguments
    /// * `ctx` - Scope (tenant) of the terminated actor
    /// * `actor_id` - The actor that terminated
    /// * `reason` - Exit reason for termination
    ///
    /// ## Behavior
    /// - Normal/Shutdown: Only sends DOWN to monitors, doesn't propagate to links
    /// - Error/Killed: Sends DOWN to monitors AND propagates EXIT to links
    /// - Linked actors with trap_exit=true receive EXIT as message
    /// - Linked actors with trap_exit=false terminate immediately
    pub async fn handle_actor_termination(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        reason: ExitReason,
    ) {
        // 1. Send DOWN to all monitors (always, regardless of exit reason)
        self.send_down_to_monitors(ctx, actor_id, &reason).await;

        // 2. Propagate EXIT to linked actors (only for error exits)
        // Normal and Shutdown exits don't propagate to links (Erlang semantics)
        let is_error = reason.is_error();
        if is_error {
            self.propagate_exit_to_links(ctx, actor_id, &reason).await;
        }

        // 3. Clean up this actor's link/monitor entries
        self.cleanup_terminated_actor_links_monitors(ctx, actor_id).await;

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %actor_id,
                reason = ?reason,
                propagated_exit_to_links = is_error,
                "Actor termination handled; link and monitor state cleaned up"
            );
        }
    }

    /// Send DOWN message to all monitors
    ///
    /// ## Purpose
    /// Notifies all monitors that the target actor has terminated.
    /// This is a one-way notification - monitors don't die.
    ///
    /// ## Arguments
    /// * `ctx` - Scope (tenant) of the terminated actor; only its tenant's monitors are notified
    /// * `actor_id` - The actor that terminated
    /// * `reason` - Exit reason
    async fn send_down_to_monitors(&self, ctx: &RequestContext, actor_id: &ActorId, reason: &ExitReason) {
        let monitors = self.actor_monitor.get_monitors(ctx, actor_id).await;
        let reason_str = exit_reason_to_string(reason);

        for monitor_link in &monitors {
            self.deliver_down(actor_id, monitor_link, &reason_str).await;
            self.notify_facets_down(
                &monitor_link.monitoring_context,
                actor_id,
                &monitor_link.monitoring_actor_id,
                reason,
            )
            .await;

            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    from = %actor_id,
                    to = %monitor_link.monitoring_actor_id,
                    monitor_ref = %monitor_link.monitor_ref,
                    reason = %reason_str,
                    "Sent __DOWN__ notification to monitoring actor"
                );
            }
        }
    }

    /// Propagate EXIT to linked actors
    ///
    /// ## Purpose
    /// Sends EXIT signals to all linked actors, causing cascading failures.
    /// Only called for error exits (Normal/Shutdown don't propagate).
    ///
    /// ## Arguments
    /// * `actor_id` - The actor that terminated
    /// * `reason` - Exit reason (must be an error)
    ///
    /// ## Behavior
    /// - Gets all linked actors
    /// - For each linked actor:
    ///   - If trap_exit=true: Sends EXIT as message to actor's mailbox
    ///   - If trap_exit=false: Terminates actor immediately with Linked reason
    async fn propagate_exit_to_links(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        reason: &ExitReason,
    ) {
        let linked_actors = self.actor_monitor.get_links(ctx, actor_id).await;

        if linked_actors.is_empty() {
            return;
        }

        let linked_count = linked_actors.len();
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                from = %actor_id,
                linked_count = linked_count,
                reason = ?reason,
                "Propagating EXIT to linked actors"
            );
        }

        let reason_str = exit_reason_to_string(reason);

        // Propagate to each linked actor
        for linked_id in &linked_actors {
            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    from = %actor_id,
                    to = %linked_id,
                    reason_str = %reason_str,
                    "Sending EXIT to linked actor"
                );
            }

            // Links never cross tenants: the EXIT is sent in the dying actor's tenant, with the
            // linked peer's namespace so remote gRPC metadata matches the target mailbox.
            // tenant-source: the dying actor's own tenant; the namespace is the peer's.
            let exit_ctx = crate::RequestContext::new_without_auth(
                ctx.tenant_id().to_string(),
                linked_id.namespace().to_string(),
            );
            let delivered = if linked_id.is_on_node(&self.local_node_id) {
                let exit_message = create_exit_message(actor_id.to_string(), &reason_str);
                self.tell_framework(&exit_ctx, linked_id, exit_message).await
            } else {
                // Cross-node: the peer-only call, which the other node checks against its
                // recorded link.
                let svc = self.actor_service.read().await.clone();
                svc.notify_actor_down(&exit_ctx, linked_id.as_ref(), actor_id.as_ref(), &reason_str, "", true)
                    .await
                    .map_err(|e| Self::remote_hop_error(linked_id, e.to_string()))
            };
            if let Err(e) = delivered {
                tracing::warn!(
                    from = %actor_id,
                    to = %linked_id,
                    error = %e,
                    "Failed to deliver __EXIT__ to linked actor"
                );
            } else if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    from = %actor_id,
                    to = %linked_id,
                    "Delivered __EXIT__ to local linked actor"
                );
            }
        }
    }

    /// Clean up link/monitor entries for terminated actor
    ///
    /// ## Purpose
    /// Removes all link and monitor entries for a terminated actor.
    ///
    /// ## Arguments
    /// * `ctx` - Scope (tenant) of the terminated actor
    /// * `actor_id` - The actor that terminated
    async fn cleanup_terminated_actor_links_monitors(&self, ctx: &RequestContext, actor_id: &ActorId) {
        self.actor_monitor
            .cleanup_monitors_for_actor(ctx, actor_id)
            .await;
        self.actor_monitor.cleanup_links_for_actor(ctx, actor_id).await;

        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %actor_id,
                "Cleaned up link/monitor entries for terminated actor"
            );
        }
    }

    /// Sends the `__DOWN__` message to one monitoring actor, locally or through the actor
    /// service. Delivery failure is logged: the monitored actor is already gone.
    async fn deliver_down(&self, actor_id: &ActorId, monitor_link: &MonitorLink, reason_str: &str) {
        let monitoring_id = &monitor_link.monitoring_actor_id;

        let delivery_result = if monitoring_id.is_on_node(&self.local_node_id) {
            let down_msg = create_down_message(actor_id, &monitor_link.monitor_ref, reason_str);
            self.dispatch_local_message(&monitor_link.monitoring_context, monitoring_id, down_msg)
                .await
        } else {
            // Cross-node: the peer-only call, answered once per monitor this node recorded.
            let svc = self.actor_service.read().await.clone();
            svc.notify_actor_down(
                &monitor_link.monitoring_context,
                monitoring_id.as_ref(),
                actor_id.as_ref(),
                reason_str,
                &monitor_link.monitor_ref,
                false,
            )
            .await
            .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))
        };
        if let Err(e) = delivery_result {
            tracing::warn!(
                from = %actor_id,
                to = %monitoring_id,
                error = %e,
                "Failed to deliver __DOWN__ to monitoring actor"
            );
        }
    }

    /// Runs the monitoring actor's facet `on_down` hooks (best effort: the actor may be remote
    /// or have no facets) and records their duration and failures.
    async fn notify_facets_down(
        &self,
        monitoring_ctx: &RequestContext,
        actor_id: &ActorId,
        monitoring_id: &ActorId,
        reason: &ExitReason,
    ) {
        let started = std::time::Instant::now();
        let result = self
            .facet_manager
            .call_on_down(
                monitoring_ctx.tenant_id(),
                monitoring_id.namespace(),
                monitoring_id.to_string(),
                actor_id.to_string(),
                reason,
            )
            .await;
        let elapsed = started.elapsed();
        log_facet_down_outcome(actor_id, monitoring_id, &result, elapsed);
        record_facet_down_metrics(monitoring_ctx, &result);
    }
}

/// Logs how the monitoring actor's facets handled a DOWN notification. A missing facet container
/// is normal (regular actors have none), so it is only a debug line.
fn log_facet_down_outcome(
    actor_id: &ActorId,
    monitoring_id: &ActorId,
    result: &Result<Vec<plexspaces_facet::FacetError>, String>,
    elapsed: std::time::Duration,
) {
    match result {
        Ok(errors) if !errors.is_empty() => tracing::warn!(
            monitoring_actor_id = %monitoring_id,
            monitored_actor_id = %actor_id,
            error_count = errors.len(),
            "Some facets failed to handle DOWN notification (continuing)"
        ),
        Ok(_) if tracing::enabled!(tracing::Level::DEBUG) => tracing::debug!(
            monitoring_actor_id = %monitoring_id,
            monitored_actor_id = %actor_id,
            duration_ms = elapsed.as_millis(),
            "All facets handled DOWN notification successfully"
        ),
        Err(error) if tracing::enabled!(tracing::Level::DEBUG) => tracing::debug!(
            monitoring_actor_id = %monitoring_id,
            monitored_actor_id = %actor_id,
            error = %error,
            "Facets not found in FacetManager (regular actor)"
        ),
        _ => {}
    }
}

/// Counts one facet DOWN notification and the facet hooks that failed, per tenant and namespace
/// of the monitoring actor.
fn record_facet_down_metrics(
    monitoring_ctx: &RequestContext,
    result: &Result<Vec<plexspaces_facet::FacetError>, String>,
) {
    let tenant_id = monitoring_ctx.tenant_id().to_string();
    let namespace = monitoring_ctx.namespace().to_string();
    if let Ok(errors) = result {
        if !errors.is_empty() {
            metrics::counter!("plexspaces_actor_facet_down_errors_total",
                "tenant_id" => tenant_id.clone(),
                "namespace" => namespace.clone()
            )
            .increment(errors.len() as u64);
        }
    }
    metrics::counter!("plexspaces_actor_facet_down_total",
        "tenant_id" => tenant_id,
        "namespace" => namespace
    )
    .increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_metrics::{keys, series_label_keys};

    #[test]
    fn facet_down_series_carry_only_tenant_and_namespace() {
        let ctx = RequestContext::new_without_auth("t1".into(), "ns1".into());
        let failure = plexspaces_facet::FacetError::NotFound("timer".into());
        let series = series_label_keys(|| {
            record_facet_down_metrics(&ctx, &Ok(vec![failure]));
            record_facet_down_metrics(&ctx, &Err("no facets".to_string()));
        });

        let scope = keys(&["tenant_id", "namespace"]);
        assert_eq!(series.len(), 2, "{:?}", series.keys());
        assert_eq!(series["plexspaces_actor_facet_down_total"], [scope.clone()]);
        assert_eq!(series["plexspaces_actor_facet_down_errors_total"], [scope]);
    }
}
