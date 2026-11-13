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

//! Link and monitor operations, local and location-transparent.

use super::{ActorRegistry, ActorRegistryError};
use crate::{ActorId, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// For operands **on this node** (others skipped): `ActorId::namespace` must match
    /// `ctx.namespace()` unless `ctx` is internal or [`RequestContext::should_skip_namespace_filter`].
    ///
    /// When **`ctx.auth_enabled`**, the actor must appear under this node’s registry inventory for
    /// **`(ctx.tenant_id(), ctx.namespace(), actor_id)`** (live sender or registered entry). No
    /// extra scans beyond that keyed check. Remote-only operands are validated on the peer when
    /// `ActorService` forwards the RPC.
    pub async fn validate_link_monitor_operand_scope(
        &self,
        ctx: &RequestContext,
        operands: &[&ActorId],
    ) -> Result<(), ActorRegistryError> {
        if ctx.internal || ctx.should_skip_namespace_filter() {
            return Ok(());
        }
        for id in operands {
            if !id.is_on_node(&self.local_node_id) {
                continue;
            }
            self.validate_one_local_operand_scope(ctx, id).await?;
        }
        Ok(())
    }

    async fn validate_one_local_operand_scope(
        &self,
        ctx: &RequestContext,
        id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        if id.namespace() != ctx.namespace() {
            return Err(ActorRegistryError::LinkMonitorDenied(format!(
                "actor {} namespace '{}' does not match request namespace '{}'",
                id,
                id.namespace(),
                ctx.namespace()
            )));
        }
        if !ctx.auth_enabled {
            return Ok(());
        }
        if self.is_actor_registered(ctx, id).await {
            return Ok(());
        }
        Err(ActorRegistryError::LinkMonitorDenied(format!(
            "actor {} is not registered under tenant '{}' namespace '{}' on this node",
            id,
            ctx.tenant_id(),
            ctx.namespace()
        )))
    }

    /// Link two actors (bidirectional death propagation)
    ///
    /// ## Purpose
    /// Creates a bidirectional link between two actors. If one dies abnormally,
    /// the other automatically dies (cascading failure). This is the foundation
    /// for supervision trees.
    ///
    /// ## Erlang Equivalent
    /// Maps to Erlang's `link/1` function.
    ///
    /// ## Arguments
    /// * `actor1_id` - First actor ID
    /// * `actor2_id` - Second actor ID
    ///
    /// ## Behavior
    /// - Links are bidirectional: if A links to B, B is automatically linked to A
    /// - Normal/Shutdown exits don't propagate to links
    /// - Error/Killed exits propagate to links (cascading failure)
    /// - If linked actor has trap_exit=true, it receives EXIT as message
    /// - If linked actor has trap_exit=false, it terminates immediately
    ///
    /// ## Returns
    /// `Ok(())` on success, `Err(ActorRegistryError)` on failure
    /// Add a bidirectional link between two **local** actors. Delegates to `ActorMonitor`.
    pub async fn local_link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        self.actor_monitor
            .add_link(ctx, actor1_id, actor2_id)
            .await
            .map_err(|e| ActorRegistryError::RegistrationFailed(e.to_string()))
    }

    /// Remove the bidirectional link between two **local** actors.
    pub async fn local_unlink(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        self.actor_monitor.remove_link(ctx, actor1_id, actor2_id).await;
        Ok(())
    }

    /// Return all actors linked to `actor_id` in the tenant of `ctx`.  Delegates to `ActorMonitor`.
    pub async fn get_links(&self, ctx: &RequestContext, actor_id: &ActorId) -> Vec<ActorId> {
        self.actor_monitor.get_links(ctx, actor_id).await
    }

    /// Register a one-way monitor in the local `ActorMonitor` only.
    ///
    /// `ctx` must be the authenticated [`RequestContext`] for the monitor-establishing
    /// operation (edge gRPC/JWT or explicit caller scope). It is stored and replayed
    /// when delivering `__DOWN__` to a remote supervisor.
    pub async fn local_monitor(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        monitor_id: &ActorId,
        monitor_ref: String,
    ) -> Result<(), ActorRegistryError> {
        self.actor_monitor
            .add_monitor(target_id, monitor_id, monitor_ref, ctx.clone())
            .await;
        Ok(())
    }

    /// Remove a specific monitor by its `monitor_ref` on this node only.
    pub async fn local_demonitor(
        &self,
        ctx: &RequestContext,
        target_id: &ActorId,
        monitor_ref: &str,
    ) -> Result<(), ActorRegistryError> {
        self.actor_monitor
            .remove_monitor(ctx, target_id, monitor_ref)
            .await;
        Ok(())
    }

    /// Establish a monitor (location-transparent): local targets update this node's monitor table;
    /// remote targets are forwarded via [`ActorService::monitor_actor`](crate::ActorService::monitor_actor).
    ///
    /// # Passivated virtual actors
    ///
    /// A monitor needs a live process to observe, so a **passivated** lazy virtual actor
    /// (registered but not activated) is reported as `ActorNotFound`; callers that need it
    /// monitored activate it first.
    pub async fn monitor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        supervisor_id: &ActorId,
    ) -> Result<String, ActorRegistryError> {
        if actor_id.is_on_node(&self.local_node_id) {
            self.validate_link_monitor_operand_scope(ctx, &[actor_id, supervisor_id])
                .await?;
            if !self.is_actor_activated(ctx, actor_id).await {
                return Err(ActorRegistryError::ActorNotFound(actor_id.to_string()));
            }
            let monitor_ref = ulid::Ulid::new().to_string();
            self.local_monitor(ctx, actor_id, supervisor_id, monitor_ref.clone())
                .await?;
            Ok(monitor_ref)
        } else {
            let svc = self.actor_service.read().await.clone();
            let callback = self.local_listen_base_url().await;
            if callback.is_empty() {
                return Err(ActorRegistryError::DependencyUnavailable(
                    "local listen URL unset; call set_local_listen_addr before cross-node monitor"
                        .into(),
                ));
            }
            svc.monitor_actor(ctx, actor_id.as_str(), supervisor_id.as_str(), &callback)
                .await
                .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))
        }
    }

    /// Cancel a monitor (location-transparent).
    pub async fn demonitor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
        supervisor_id: &ActorId,
        monitor_ref: &str,
    ) -> Result<(), ActorRegistryError> {
        if actor_id.is_on_node(&self.local_node_id) {
            self.validate_link_monitor_operand_scope(ctx, &[actor_id, supervisor_id])
                .await?;
            self.local_demonitor(ctx, actor_id, monitor_ref).await
        } else {
            let svc = self.actor_service.read().await.clone();
            svc.demonitor_actor(ctx, actor_id.as_str(), supervisor_id.as_str(), monitor_ref)
                .await
                .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))
        }
    }

    /// Bidirectional link between two actors (location-transparent via [`ActorService`](crate::ActorService)).
    ///
    /// # Passivated virtual actors
    ///
    /// Same policy as [`Self::monitor`]: a link needs live processes on both ends, so a
    /// passivated lazy virtual actor must be activated before it can be linked.
    pub async fn link(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        if actor1_id == actor2_id {
            return Err(ActorRegistryError::RegistrationFailed(
                "Cannot link actor to itself".into(),
            ));
        }
        let local = &self.local_node_id;
        if actor1_id.is_on_node(local) {
            if actor2_id.is_on_node(local) {
                self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
                    .await?;
                return self.local_link(ctx, actor1_id, actor2_id).await;
            }
            self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
                .await?;
            // Guard: if this node already recorded the link, a return-RPC from the peer arrived.
            // Registering locally without calling back breaks the cross-node echo cycle.
            let already_linked = self.get_links(ctx, actor1_id).await.contains(actor2_id);
            self.local_link(ctx, actor1_id, actor2_id).await?;
            if !already_linked {
                let svc = self.actor_service.read().await.clone();
                svc.link_actor(ctx, actor2_id.as_str(), actor1_id.as_str())
                    .await
                    .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
            }
            return Ok(());
        }
        if actor2_id.is_on_node(local) {
            // Guard: if this node already recorded the link, the peer has already been notified.
            let already_linked = self.get_links(ctx, actor2_id).await.contains(actor1_id);
            if !already_linked {
                let svc = self.actor_service.read().await.clone();
                svc.link_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
                    .await
                    .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
            }
            self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
                .await?;
            self.local_link(ctx, actor1_id, actor2_id).await?;
            return Ok(());
        }
        let svc = self.actor_service.read().await.clone();
        svc.link_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
            .await
            .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
        svc.link_actor(ctx, actor2_id.as_str(), actor1_id.as_str())
            .await
            .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
        Ok(())
    }

    /// Remove a bidirectional link (location-transparent via [`ActorService`](crate::ActorService)).
    pub async fn unlink(
        &self,
        ctx: &RequestContext,
        actor1_id: &ActorId,
        actor2_id: &ActorId,
    ) -> Result<(), ActorRegistryError> {
        let local = &self.local_node_id;
        if actor1_id.is_on_node(local) {
            if actor2_id.is_on_node(local) {
                self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
                    .await?;
                return self.local_unlink(ctx, actor1_id, actor2_id).await;
            }
            self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
                .await?;
            // Guard: only send the RPC if the link exists locally; absence means the return-RPC
            // from the peer already processed this unlink and we must not echo back.
            let was_linked = self.get_links(ctx, actor1_id).await.contains(actor2_id);
            self.local_unlink(ctx, actor1_id, actor2_id).await?;
            if was_linked {
                let svc = self.actor_service.read().await.clone();
                svc.unlink_actor(ctx, actor2_id.as_str(), actor1_id.as_str())
                    .await
                    .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
            }
            return Ok(());
        }
        if actor2_id.is_on_node(local) {
            let was_linked = self.get_links(ctx, actor2_id).await.contains(actor1_id);
            if was_linked {
                let svc = self.actor_service.read().await.clone();
                svc.unlink_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
                    .await
                    .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
            }
            self.validate_link_monitor_operand_scope(ctx, &[actor1_id, actor2_id])
                .await?;
            self.local_unlink(ctx, actor1_id, actor2_id).await?;
            return Ok(());
        }
        let svc = self.actor_service.read().await.clone();
        svc.unlink_actor(ctx, actor1_id.as_str(), actor2_id.as_str())
            .await
            .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
        svc.unlink_actor(ctx, actor2_id.as_str(), actor1_id.as_str())
            .await
            .map_err(|e| ActorRegistryError::SendFailed(e.to_string()))?;
        Ok(())
    }

}
