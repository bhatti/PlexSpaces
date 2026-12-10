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

//! Actor monitors, links and lifecycle subscriptions at the node boundary.
//!
//! Local link and unlink behavior is owned by `ActorRegistry`. The node keeps this surface
//! because remote resolution (is the target on another node, and is that node known?) belongs
//! at the node boundary rather than in the local actor registry.

use super::definition::Node;
use super::error::NodeError;
use super::types::{MonitorRef, NodeId};
use plexspaces_actor::{ActorId, RequestContext};

impl Node {
    /// Maps the registry's error type onto the node API error type.
    fn map_actor_registry_error(e: plexspaces_actor::ActorRegistryError) -> NodeError {
        use plexspaces_actor::ActorRegistryError;
        match e {
            ActorRegistryError::ActorNotFound(id) => NodeError::ActorNotFound(id),
            ActorRegistryError::SendFailed(msg) => NodeError::NetworkError(msg),
            ActorRegistryError::RegistrationFailed(msg) => NodeError::InvalidArgument(msg),
            ActorRegistryError::LookupFailed(msg) => NodeError::InvalidArgument(msg),
            ActorRegistryError::UnregistrationFailed(msg) => NodeError::InvalidArgument(msg),
            ActorRegistryError::Timeout => {
                NodeError::InvalidArgument("ActorRegistry timeout".into())
            }
            ActorRegistryError::ActorStopped => NodeError::NetworkError(e.to_string()),
            ActorRegistryError::DependencyUnavailable(m) => NodeError::InvalidArgument(m),
            ActorRegistryError::VisibilityDenied(m) => NodeError::InvalidArgument(m),
            ActorRegistryError::LinkMonitorDenied(m) => NodeError::InvalidArgument(m),
            // No gRPC handler calls these node methods (they use the registry and map the denial
            // to PERMISSION_DENIED), so a restricted caller never gets here: like its siblings.
            denied @ ActorRegistryError::NamespaceNotAllowed => {
                NodeError::InvalidArgument(denied.to_string())
            }
            unavailable @ ActorRegistryError::RemoteNodeUnavailable => {
                NodeError::NetworkError(unavailable.to_string())
            }
            // Only link/monitor limits arrive here: registration (and so the actor quota) has no
            // node-level method, and its refusal keeps RESOURCE_EXHAUSTED through the registry.
            ActorRegistryError::InvalidOperation(text) | ActorRegistryError::LimitReached(text) => {
                NodeError::InvalidArgument(text.to_string())
            }
            busy @ ActorRegistryError::OperationInProgress => {
                NodeError::InvalidArgument(busy.to_string())
            }
            ActorRegistryError::TooManyAsksInFlight => {
                NodeError::DeliveryFailed("Too many asks in flight for the tenant".into())
            }
            ActorRegistryError::MailboxFull { depth, capacity, retry_after_ms } => {
                NodeError::MailboxFull { depth, capacity, retry_after_ms }
            }
        }
    }

    /// Monitor an actor (Erlang-style location-transparent monitoring).
    ///
    /// Establishes a one-way watch: when `actor_id` terminates for any reason
    /// a `__DOWN__` control message is delivered to `supervisor_id`'s mailbox.
    /// Works identically for local and remote actors.
    ///
    /// Returns a ULID `monitor_ref` that can be passed to [`Self::demonitor`].
    pub async fn monitor(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        actor_id: &ActorId,
        supervisor_id: &ActorId,
    ) -> Result<MonitorRef, NodeError> {
        if !actor_id.is_on_node(self.id.as_str()) {
            let remote_node = NodeId::new(actor_id.node_id().to_string());
            self.lookup_node_address(&remote_node).await?;
        }
        let registry = self.actor_registry().await?;
        let result = registry
            .monitor(ctx, actor_id, supervisor_id)
            .await
            .map_err(Self::map_actor_registry_error);
        match &result {
            Ok(monitor_ref) => {
                metrics::counter!("plexspaces_node_monitor_established_total",
                    "node_id" => self.id.as_str().to_string(),
                    "local" => (actor_id.node_id() == self.id.as_str()).to_string()
                )
                .increment(1);
                tracing::debug!(
                    actor_id = %actor_id,
                    supervisor_id = %supervisor_id,
                    monitor_ref = %monitor_ref,
                    node_id = %self.id.as_str(),
                    "Monitor established"
                );
            }
            Err(e) => {
                tracing::warn!(
                    actor_id = %actor_id,
                    supervisor_id = %supervisor_id,
                    error = %e,
                    "Monitor failed"
                );
            }
        }
        result
    }

    /// Cancel a previously established monitor (idempotent).
    ///
    /// Removes the monitor identified by `monitor_ref` so `supervisor_id` no
    /// longer receives `__DOWN__` when `actor_id` terminates.  Safe to call
    /// multiple times — missing refs are silently ignored.
    pub async fn demonitor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        supervisor_id: &ActorId,
        monitor_ref: &str,
    ) -> Result<(), NodeError> {
        let registry = self.actor_registry().await?;
        let result = registry
            .demonitor(ctx, actor_id, supervisor_id, monitor_ref)
            .await
            .map_err(Self::map_actor_registry_error);
        if let Err(ref e) = result {
            tracing::warn!(
                actor_id = %actor_id,
                supervisor_id = %supervisor_id,
                monitor_ref = %monitor_ref,
                error = %e,
                "Demonitor failed"
            );
        } else {
            metrics::counter!("plexspaces_node_monitor_cancelled_total",
                "node_id" => self.id.as_str().to_string()
            )
            .increment(1);
            tracing::debug!(
                actor_id = %actor_id,
                supervisor_id = %supervisor_id,
                monitor_ref = %monitor_ref,
                "Monitor cancelled"
            );
        }
        result
    }

    /// Link two actors for bidirectional death propagation (Erlang link/1)
    ///
    /// ## Purpose
    /// Creates a bidirectional link between two actors. When one actor dies abnormally,
    /// the linked actor automatically dies (cascading failure).
    ///
    /// ## Erlang Philosophy
    /// Equivalent to Erlang's `link(Pid)` - creates bidirectional link.
    /// If either process dies abnormally, the other dies too.
    ///
    /// ## Arguments
    /// * `actor_id` - First actor in the link
    /// * `linked_actor_id` - Second actor in the link (bidirectional)
    /// * `ctx` - RequestContext for tenant/namespace isolation
    ///
    /// ## Returns
    /// Success or error
    ///
    /// ## Errors
    /// - `NodeError::ActorNotFound` if either actor doesn't exist
    /// - `NodeError::NetworkError` if remote actor link fails
    ///
    /// ## Design Notes
    /// - Links are bidirectional (if A links to B, B is linked to A)
    /// - Links only propagate abnormal deaths (not "normal" shutdowns)
    /// - Links are used internally by supervision (parent-child relationships)
    /// - Links can be created explicitly via this API
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_actor::{ActorId, RequestContext, RequestContextExt};
    /// # use plexspaces_node::{Node, NodeError};
    /// # async fn example(node: &Node, actor1: &ActorId, actor2: &ActorId) -> Result<(), NodeError> {
    /// // Link two actors (with RequestContext for tenant isolation)
    /// let ctx = RequestContext::new_without_auth("tenant-1".to_string(), "namespace-1".to_string());
    /// node.link(&ctx, actor1, actor2).await?;
    ///
    /// // If actor-1 dies abnormally, actor-2 automatically dies
    /// // If actor-2 dies abnormally, actor-1 automatically dies
    /// # Ok(())
    /// # }
    /// ```
    pub async fn link(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        linked_actor_id: &ActorId,
    ) -> Result<(), NodeError> {
        if actor_id == linked_actor_id {
            return Err(NodeError::InvalidArgument(
                plexspaces_actor::actor_monitor::LinkError::SelfLink.to_string(),
            ));
        }
        let registry = self.actor_registry().await?;
        registry
            .link(ctx, actor_id, linked_actor_id)
            .await
            .map_err(Self::map_actor_registry_error)
    }

    /// Unlink two actors (Erlang unlink/1 equivalent)
    ///
    /// ## Purpose
    /// Removes the bidirectional link between two actors. After unlinking,
    /// actors can die independently without cascading failures.
    ///
    /// ## Arguments
    /// * `actor_id` - First actor in the link
    /// * `linked_actor_id` - Second actor in the link
    /// * `ctx` - RequestContext for tenant/namespace isolation on remote RPCs
    ///
    /// ## Returns
    /// Success or error
    ///
    /// ## Errors
    /// - `NodeError::ActorNotFound` if either actor doesn't exist
    /// - `NodeError::NetworkError` if remote actor unlink fails
    pub async fn unlink(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        linked_actor_id: &ActorId,
    ) -> Result<(), NodeError> {
        let registry = self.actor_registry().await?;
        registry
            .unlink(ctx, actor_id, linked_actor_id)
            .await
            .map_err(Self::map_actor_registry_error)
    }

    /// Subscribe to the lifecycle events of the tenant of `ctx` (JavaNOW-inspired
    /// channel/subscriber pattern); the system scope receives every tenant's.
    ///
    /// ## Purpose
    /// Allows observability backends (Prometheus exporters, StatsD forwarders, OpenTelemetry,
    /// custom monitoring systems) to subscribe to actor lifecycle events.
    ///
    /// ## Delivery
    /// The subscription has its own bounded queue
    /// ([`plexspaces_actor::LIFECYCLE_SUBSCRIBER_CAPACITY`] events); a subscriber that falls
    /// behind misses events (counted in `plexspaces_actor_lifecycle_events_dropped_total`)
    /// instead of slowing the actors down, and one whose receiver is dropped is removed. At most
    /// [`plexspaces_actor::MAX_LIFECYCLE_SUBSCRIBERS`] subscriptions are live at a time; further
    /// ones fail with [`NodeError::TooManyLifecycleSubscribers`].
    ///
    /// ## Usage
    /// ```ignore
    /// // Prometheus exporter subscribes
    /// let mut subscription = node.subscribe_lifecycle_events(&ctx).await?;
    ///
    /// // Exporter processes events
    /// while let Some(event) = subscription.events.recv().await {
    ///     match event.event_type {
    ///         ActorCreated => metrics::counter!("actor_spawn_total").increment(1),
    ///         ActorTerminated => metrics::gauge!("actor_active").decrement(1.0),
    ///         ActorFailed => metrics::counter!("actor_error_total").increment(1),
    ///         _ => {}
    ///     }
    /// }
    /// ```
    ///
    /// ## Integration with Observability Backends
    /// - **Prometheus**: Convert events to metrics (counters, gauges, histograms)
    /// - **StatsD**: Batch events and send via UDP
    /// - **OpenTelemetry**: Create spans from lifecycle events for distributed tracing
    /// - **Custom**: User-defined event processing
    pub async fn subscribe_lifecycle_events(
        &self,
        ctx: &RequestContext,
    ) -> Result<plexspaces_actor::LifecycleSubscription, NodeError> {
        self.actor_registry()
            .await?
            .subscribe_lifecycle_events(ctx)
            .map_err(|e| NodeError::TooManyLifecycleSubscribers(e.to_string()))
    }

    /// Ends one lifecycle subscription (its receiver yields `None`); other subscribers keep
    /// receiving events.
    pub async fn unsubscribe_lifecycle_events(
        &self,
        id: plexspaces_actor::LifecycleSubscriptionId,
    ) -> Result<(), NodeError> {
        self.actor_registry().await?.unsubscribe_lifecycle_events(id);
        Ok(())
    }
}
